//! The address book as a lookup: which contact owns a phone number or an email,
//! however either side wrote it down.

use std::collections::{HashMap, HashSet};

use crate::model::{Chat, Contact, GroupEvent, Handle, Message};

/// Shorter numbers (a local number, a short code) only match digit for digit.
const NATIONAL_DIGITS: usize = 8;

/// An address reduced to what identifies it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Address {
    /// An email, or an alphanumeric sender id like "Wise".
    Name(String),
    Phone {
        digits: String,
        international: bool,
    },
}

impl Address {
    fn parse(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        if raw.contains('@') || raw.chars().any(char::is_alphabetic) {
            return Some(Address::Name(raw.to_lowercase()));
        }
        // "+44 (0)20 ...": the bracketed zero is only dialled inside the country.
        let written = raw.replace("(0)", "");
        let digits: String = written.chars().filter(char::is_ascii_digit).collect();
        let plus = written.trim_start_matches(|c: char| !c.is_ascii_digit() && c != '+').starts_with('+');
        let (digits, international) = match digits.strip_prefix("00") {
            Some(rest) if !plus && rest.len() >= NATIONAL_DIGITS => (rest, true),
            _ if plus => (digits.as_str(), true),
            // The trunk zero goes when the country code comes in.
            _ => (digits.strip_prefix('0').filter(|rest| rest.len() >= NATIONAL_DIGITS).unwrap_or(&digits), false),
        };
        (!digits.is_empty()).then(|| Address::Phone { digits: digits.to_owned(), international })
    }
}

/// The ITU country calling codes: 1 and 7, the two-digit ones, and three digits in every other zone.
fn is_calling_code(digits: &str) -> bool {
    let Ok(code) = digits.parse::<u16>() else { return false };
    let two = |code: u16| matches!(code, 20 | 27 | 30..=34 | 36 | 39..=41 | 43..=49 | 51..=58 | 60..=66 | 81 | 82 | 84 | 86 | 90..=95 | 98);
    match digits.len() {
        1 => matches!(code, 1 | 7),
        2 => two(code),
        3 => (200..1000).contains(&code) && !(700..800).contains(&code) && !two(code / 10),
        _ => false,
    }
}

/// Whether `national` is `international` without its country code.
fn is_national_form(national: &str, international: &str) -> bool {
    international.strip_suffix(national).is_some_and(is_calling_code)
}

/// Values by address. An exact number wins; a number stored without its country
/// code matches the international one it is the rest of, as long as everything it
/// matches agrees on the value. Two international numbers only match when they are
/// equal, so +1 212 555 0100 never answers for +1 312 555 0100.
#[derive(Clone, Debug)]
pub struct AddressMap<T> {
    exact: HashMap<String, T>,
    /// Phone numbers by their last eight digits.
    tails: HashMap<String, Vec<(String, bool)>>,
}

impl<T> Default for AddressMap<T> {
    fn default() -> Self {
        Self { exact: HashMap::new(), tails: HashMap::new() }
    }
}

pub(crate) fn is_international(address: &str) -> bool {
    matches!(Address::parse(address), Some(Address::Phone { international: true, .. }))
}

/// One spelling for every way of writing the same address, country code or not aside.
pub(crate) fn canonical(address: &str) -> Option<String> {
    Address::parse(address).map(|address| match address {
        Address::Name(name) => name,
        Address::Phone { digits, .. } => digits,
    })
}

fn same_name(a: &str, b: &str) -> bool {
    a.split_whitespace().map(str::to_lowercase).eq(b.split_whitespace().map(str::to_lowercase))
}

/// What an address on all of `cards` shows, in whatever order they came: one name, as in Messages.
fn shown_of(mut cards: Vec<&Entry>) -> Entry {
    cards.sort_by(|a, b| (a.name.trim(), &a.id).cmp(&(b.name.trim(), &b.id)));
    let name = cards[0].name.trim().to_owned();
    let avatar = cards.iter().filter(|card| same_name(&card.name, &name)).find_map(|card| card.avatar.clone());
    Entry { id: None, name, avatar }
}

fn tail(digits: &str) -> Option<&str> {
    digits.len().checked_sub(NATIONAL_DIGITS).map(|start| &digits[start..])
}

impl<T: PartialEq> AddressMap<T> {
    pub fn insert(&mut self, address: &str, value: T) {
        match Address::parse(address) {
            None => {}
            Some(Address::Name(name)) => {
                self.exact.insert(name, value);
            }
            Some(Address::Phone { digits, international }) => {
                if let Some(tail) = tail(&digits) {
                    self.tails.entry(tail.to_owned()).or_default().push((digits.clone(), international));
                }
                self.exact.insert(digits, value);
            }
        }
    }

    pub fn get(&self, address: &str) -> Option<&T> {
        self.find(address).map(|(_, value)| value)
    }

    /// The value and the address it is kept under.
    fn find(&self, address: &str) -> Option<(&str, &T)> {
        let (digits, international) = match Address::parse(address)? {
            Address::Name(name) => return self.exact.get_key_value(&name).map(|(key, value)| (key.as_str(), value)),
            Address::Phone { digits, international } => (digits, international),
        };
        if let Some((key, value)) = self.exact.get_key_value(&digits) {
            return Some((key, value));
        }
        let mut found: Option<(&str, &T)> = None;
        for (other, other_international) in self.tails.get(tail(&digits)?)? {
            if (international && *other_international)
                || !(is_national_form(other, &digits) || is_national_form(&digits, other))
            {
                continue;
            }
            let value = self.exact.get(other)?;
            if found.is_some_and(|(_, first)| first != value) {
                return None;
            }
            found = Some((other, value));
        }
        found
    }

    pub fn is_empty(&self) -> bool {
        self.exact.is_empty()
    }
}

#[derive(Clone, Debug)]
struct Entry {
    /// None for an address on several cards.
    id: Option<String>,
    name: String,
    avatar: Option<String>,
}

/// Name, photo and contact id by address.
#[derive(Clone, Debug, Default)]
pub struct ContactIndex {
    entries: Vec<Entry>,
    by_address: AddressMap<usize>,
    /// Numbers on a card without their country code that more than one of the
    /// people in the chats could have. They name neither.
    contested: HashSet<String>,
}

impl ContactIndex {
    /// An address on several cards could be any of those people, a landline at home
    /// say. It shows the first of their names and is owned by none of them, so no two
    /// conversations are taken for one person's. The same name does not make two
    /// cards one person, a father and a son say.
    pub fn new(contacts: &[Contact]) -> Self {
        let mut index = ContactIndex::default();
        let mut cards_of: HashMap<String, Vec<usize>> = HashMap::new();
        let mut shared: HashMap<Vec<usize>, usize> = HashMap::new();
        // A card with no name says nothing about who a number belongs to.
        for contact in contacts.iter().filter(|contact| !contact.name.trim().is_empty()) {
            let card = index.entries.len();
            index.entries.push(Entry {
                id: Some(contact.id.clone()),
                name: contact.name.clone(),
                avatar: contact.avatar.clone(),
            });
            for address in &contact.addresses {
                let Some(key) = canonical(address) else { continue };
                let cards = cards_of.entry(key).or_default();
                // One card can have a number twice, and be listed twice.
                if !cards.iter().any(|other| index.entries[*other].id == index.entries[card].id) {
                    cards.push(card);
                }
                let entry = match cards.as_slice() {
                    [one] => *one,
                    several => *shared.entry(several.to_vec()).or_insert_with(|| {
                        index.entries.push(shown_of(several.iter().map(|card| &index.entries[*card]).collect()));
                        index.entries.len() - 1
                    }),
                };
                index.by_address.insert(address, entry);
            }
        }
        index
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// This index with the numbers contested that are so among the people in `chats`.
    pub fn among<'a>(&self, chats: impl IntoIterator<Item = &'a Chat>) -> Self {
        self.with_contested(self.contest(chats))
    }

    /// What `contested` is with these chats.
    pub(crate) fn contest<'a>(&self, chats: impl IntoIterator<Item = &'a Chat>) -> HashSet<String> {
        let mut claims: HashMap<&str, HashSet<String>> = HashMap::new();
        for handle in chats.into_iter().flat_map(|chat| &chat.participants) {
            if let Some((card, _)) = self.by_address.find(&handle.address) {
                claims.entry(card).or_default().extend(canonical(&handle.address).filter(|own| own != card));
            }
        }
        claims.into_iter().filter(|(_, numbers)| numbers.len() > 1).map(|(card, _)| card.to_owned()).collect()
    }

    pub(crate) fn contested(&self) -> &HashSet<String> {
        &self.contested
    }

    pub(crate) fn with_contested(&self, contested: HashSet<String>) -> Self {
        Self { contested, ..self.clone() }
    }

    fn lookup(&self, address: &str) -> Option<&Entry> {
        let (card, &entry) = self.by_address.find(address)?;
        let doubtful = self.contested.contains(card) && canonical(address).is_none_or(|own| own != card);
        (!doubtful).then(|| &self.entries[entry])
    }

    /// The id of the contact that owns `address`, when that is one person.
    pub fn owner(&self, address: &str) -> Option<&str> {
        self.lookup(address).and_then(|entry| entry.id.as_deref())
    }

    pub fn resolve(&self, address: &str) -> Option<&str> {
        self.lookup(address).map(|entry| entry.name.as_str())
    }

    pub fn avatar(&self, address: &str) -> Option<&str> {
        self.lookup(address).and_then(|entry| entry.avatar.as_deref())
    }

    fn matches(&self, handle: &Handle) -> bool {
        let entry = self.lookup(&handle.address);
        handle.name.as_deref() == entry.map(|entry| entry.name.as_str())
            && handle.avatar.as_deref() == entry.and_then(|entry| entry.avatar.as_deref())
    }

    pub(crate) fn named(&self, mut handle: Handle) -> Handle {
        if !self.is_empty() {
            self.label(&mut handle);
        }
        handle
    }

    fn label(&self, handle: &mut Handle) {
        let entry = self.lookup(&handle.address);
        handle.name = entry.map(|entry| entry.name.clone());
        handle.avatar = entry.and_then(|entry| entry.avatar.clone());
    }

    /// `message` under the names in this index, or None when it already carries them.
    pub fn relabel_message(&self, message: &Message) -> Option<Message> {
        if handles(message).all(|handle| self.matches(handle)) {
            return None;
        }
        let mut next = message.clone();
        for handle in
            next.sender.iter_mut().chain(next.tapbacks.iter_mut().filter_map(|tapback| tapback.sender.as_mut()))
        {
            self.label(handle);
        }
        if let Some(GroupEvent::Join { who: Some(who) } | GroupEvent::Remove { who: Some(who) }) = &mut next.group_event
        {
            self.label(who);
        }
        Some(next)
    }

    /// `chat` under the names in this index, or None when it already carries them.
    pub fn relabel_chat(&self, chat: &Chat) -> Option<Chat> {
        let last_message = chat.last_message.as_ref().and_then(|message| self.relabel_message(message));
        if last_message.is_none() && chat.participants.iter().all(|handle| self.matches(handle)) {
            return None;
        }
        let mut next = chat.clone();
        next.participants.iter_mut().for_each(|handle| self.label(handle));
        if last_message.is_some() {
            next.last_message = last_message;
        }
        Some(next)
    }
}

fn handles(message: &Message) -> impl Iterator<Item = &Handle> {
    let who = match &message.group_event {
        Some(GroupEvent::Join { who } | GroupEvent::Remove { who }) => who.as_ref(),
        _ => None,
    };
    message.sender.iter().chain(message.tapbacks.iter().filter_map(|tapback| tapback.sender.as_ref())).chain(who)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn contact(id: &str, name: &str, addresses: &[&str], avatar: Option<&str>) -> Contact {
        Contact {
            id: id.into(),
            name: name.into(),
            addresses: addresses.iter().map(|&address| address.into()).collect(),
            avatar: avatar.map(str::to_owned),
        }
    }

    #[test]
    fn matches_a_number_however_either_side_wrote_it() {
        let contacts = ContactIndex::new(&[
            contact("1", "Casey", &["+1 (555) 555-0100"], None),
            contact("2", "Marta", &["612 34 56 78"], None),
        ]);
        for written in ["5555550100", "15555550100", "+15555550100", "001 555 555 0100"] {
            assert_eq!(contacts.resolve(written), Some("Casey"), "{written}");
        }
        for written in ["+34612345678", "0034612345678", "612345678"] {
            assert_eq!(contacts.resolve(written), Some("Marta"), "{written}");
        }
        assert_eq!(contacts.resolve("+34600000000"), None);
    }

    #[test]
    fn drops_the_trunk_zero_written_in_front_of_or_inside_a_number() {
        let contacts = ContactIndex::new(&[
            contact("1", "Ine", &["0470 00 00 01"], None),
            contact("2", "Joe", &["+44 (0)20 7946 0000"], None),
        ]);
        assert_eq!(contacts.resolve("+32470000001"), Some("Ine"));
        assert_eq!(contacts.resolve("+442079460000"), Some("Joe"));
    }

    #[test]
    fn keeps_two_international_numbers_apart_when_only_their_ends_agree() {
        let contacts = ContactIndex::new(&[contact("1", "New York", &["+1 212 555 0100"], None)]);
        assert_eq!(contacts.resolve("+13125550100"), None);
        assert_eq!(contacts.resolve("+12125550100"), Some("New York"));
    }

    #[test]
    fn a_number_without_its_country_belongs_to_nobody_when_two_people_could_have_it() {
        let spain = contact("1", "Marta", &["+34 612 345 678"], None);
        let france = contact("2", "Luc", &["+33 612 345 678"], None);
        let contacts = ContactIndex::new(&[spain.clone(), france.clone()]);
        assert_eq!(contacts.resolve("612345678"), None);
        assert_eq!(contacts.resolve("+34612345678"), Some("Marta"));
        assert_eq!(contacts.resolve("+33612345678"), Some("Luc"));
        assert_eq!(
            ContactIndex::new(&[spain.clone(), france, contact("3", "Ana", &["612345678"], None)]).resolve("612345678"),
            Some("Ana")
        );
        // Twice the same person is not a doubt.
        assert_eq!(
            ContactIndex::new(&[contact("1", "Marta", &["+34612345678", "+33612345678"], None)]).resolve("612345678"),
            Some("Marta")
        );
    }

    #[test]
    fn matches_eight_digit_countries_and_leaves_short_codes_exact() {
        let contacts =
            ContactIndex::new(&[contact("1", "Mads", &["20 12 34 56"], None), contact("2", "Carrier", &["222"], None)]);
        assert_eq!(contacts.resolve("+4520123456"), Some("Mads"));
        assert_eq!(contacts.resolve("222"), Some("Carrier"));
        assert_eq!(contacts.resolve("00222"), None);
        assert_eq!(contacts.resolve("+34600111222"), None);
        // Ends in the same eight digits, but what is in front of them is no country.
        assert_eq!(contacts.resolve("+12120123456"), None);
    }

    #[test]
    fn compares_emails_and_sender_ids_without_case_and_never_by_their_digits() {
        let contacts = ContactIndex::new(&[
            contact("1", "Drew", &["Drew@Example.com"], None),
            contact("2", "Shop", &["Info2"], None),
        ]);
        assert_eq!(contacts.resolve("drew@example.com"), Some("Drew"));
        assert_eq!(contacts.resolve("INFO2"), Some("Shop"));
        assert_eq!(contacts.resolve("Promo2"), None);
    }

    #[test]
    fn a_card_without_a_name_never_hides_one_that_has_it() {
        let contacts = ContactIndex::new(&[
            contact("1", "Casey", &["+15555550100"], None),
            contact("2", "", &["+15555550100"], None),
        ]);
        assert_eq!(contacts.resolve("+15555550100"), Some("Casey"));
        assert_eq!(contacts.owner("+15555550100"), Some("1"));
    }

    #[test]
    fn an_address_on_the_cards_of_two_people_shows_one_name_and_belongs_to_neither() {
        let ana = contact("1", "Ana Ruiz", &["+34 922 123 456", "home@example.com", "+34600000001"], Some("/ana.jpg"));
        let ben = contact("2", "Ben Ruiz", &["0034922123456", "Home@example.com"], Some("/ben.jpg"));
        for cards in [[ana.clone(), ben.clone()], [ben, ana.clone()]] {
            let contacts = ContactIndex::new(&cards);
            for address in ["+34922123456", "922123456", "home@example.com"] {
                assert_eq!(contacts.resolve(address), Some("Ana Ruiz"), "{address}");
                assert_eq!((contacts.owner(address), contacts.avatar(address)), (None, Some("/ana.jpg")));
            }
            assert_eq!(
                (contacts.resolve("+34600000001"), contacts.owner("+34600000001")),
                (Some("Ana Ruiz"), Some("1"))
            );
        }
        // The photo is never that of somebody else than the name.
        let bare = contact("1", "Ana Ruiz", &["+34922123456"], None);
        let photographed = contact("2", "Ben Ruiz", &["+34922123456"], Some("/ben.jpg"));
        assert_eq!(ContactIndex::new(&[photographed, bare]).avatar("+34922123456"), None);
        // The same name twice is still two cards.
        let again = contact("3", " ana  ruiz", &["+34922123456"], None);
        for cards in [[again.clone(), ana.clone()], [ana, again]] {
            let contacts = ContactIndex::new(&cards);
            assert_eq!((contacts.owner("+34922123456"), contacts.resolve("+34922123456")), (None, Some("Ana Ruiz")));
            assert_eq!(contacts.avatar("+34922123456"), Some("/ana.jpg"));
        }
    }

    #[test]
    fn resolves_an_avatar_with_the_same_address_normalisation_as_the_name() {
        let contacts = ContactIndex::new(&[
            contact("1", "Casey", &["+1 (555) 555-0100"], Some("/cache/avatars/contact-1.jpg")),
            contact("2", "Drew", &["drew@example.com"], None),
        ]);
        assert_eq!(contacts.avatar("5555550100"), Some("/cache/avatars/contact-1.jpg"));
        assert_eq!(contacts.avatar("drew@example.com"), None);
        assert_eq!(contacts.avatar("+15555559999"), None);
    }
}
