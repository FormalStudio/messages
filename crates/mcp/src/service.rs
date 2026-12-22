//! Whether a message comes from the service someone asked for. Its sender and the site on its
//! autofill line say who it is from. The text only counts when those two name nobody: anyone can
//! write "Apple" in a message.

use std::sync::LazyLock;

use messages_core::Message;
use regex::Regex;

/// What services call themselves when they send for many.
static NOBODY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:auth(?:msg|sms|code)?|verif(?:y|ication|ica)|info(?:sms|msg)?|sms(?:info|code)?|notice|codes?|otp|2fa|msg|alerts?|security|noreply)$").expect("a valid pattern")
});
/// Where people have an address, which says nothing about who writes from it.
const MAIL: [&str; 11] = ["gmail", "googlemail", "icloud", "me", "mac", "outlook", "hotmail", "live", "msn", "yahoo", "proton"];
/// `example.co.uk` is Example's.
const SECOND_LEVEL: [&str; 9] = ["co", "com", "org", "net", "gob", "gov", "edu", "ac", "nom"];

/// The words of `text` in lower case. `PayPal` is two, and so is `AmazonES`.
fn words(text: &str) -> Vec<String> {
    let mut words = vec![String::new()];
    let mut before = ' ';
    for c in text.chars() {
        if !c.is_alphanumeric() || (before.is_lowercase() && c.is_uppercase()) {
            words.push(String::new());
        }
        if c.is_alphanumeric() {
            words.last_mut().expect("never empty").extend(c.to_lowercase());
        }
        before = c;
    }
    words.retain(|word| !word.is_empty());
    words
}

/// Whether `text` has `wanted` in it as whole words, however either of them is split.
fn mentions(text: &str, wanted: &str) -> bool {
    let (words, wanted) = (words(text), words(wanted).concat());
    !wanted.is_empty()
        && (0..words.len()).any(|start| {
            let mut rest = wanted.as_str();
            words[start..].iter().map_while(|word| rest.strip_prefix(word.as_str()).inspect(|left| rest = left)).any(str::is_empty)
        })
}

/// The part of a domain that someone chose: `apple` in `idmsa.apple.com`.
fn owner(domain: &str) -> &str {
    let mut labels: Vec<&str> = domain.split('.').collect();
    let country = labels.pop().is_some_and(|last| last.len() == 2);
    if country && labels.len() > 1 && labels.last().is_some_and(|label| SECOND_LEVEL.contains(label)) {
        labels.pop();
    }
    labels.pop().unwrap_or(domain)
}

/// `Apple Account` is Apple's.
fn begins(wanted: &str, name: &str) -> bool {
    !name.is_empty() && wanted.split_whitespace().next().is_some_and(|first| words(first).concat() == name)
}

/// `wanted` can be a name or a domain.
fn owns(domain: &str, wanted: &str) -> bool {
    let (domain, wanted) = (domain.to_lowercase(), wanted.to_lowercase());
    if wanted.contains('.') && !wanted.contains(char::is_whitespace) {
        return domain == wanted || domain.ends_with(&format!(".{wanted}")) || wanted.ends_with(&format!(".{domain}"));
    }
    let owner = words(owner(&domain)).concat();
    words(&wanted).concat() == owner || begins(&wanted, &owner)
}

/// Whether a sender is `wanted`. None when it does not say who it is, like most phone numbers.
fn sent_by(sender: &str, wanted: &str) -> Option<bool> {
    let digits = |text: &str| text.chars().filter(char::is_ascii_digit).collect::<String>();
    let lettered = |text: &str| text.contains(char::is_alphabetic);
    if sender.is_empty() || sender.starts_with("urn:") {
        return None;
    }
    if sender.eq_ignore_ascii_case(wanted) {
        return Some(true);
    }
    if !lettered(sender) {
        let number = digits(wanted);
        return (!lettered(wanted)).then(|| !number.is_empty() && digits(sender).ends_with(&number));
    }
    if let Some((_, domain)) = sender.split_once('@') {
        return Some(!MAIL.contains(&owner(&domain.to_lowercase())) && owns(domain, wanted));
    }
    if NOBODY.is_match(&words(sender).concat()) {
        return None;
    }
    let name = if wanted.contains('.') && !wanted.contains(char::is_whitespace) { owner(wanted) } else { wanted };
    Some(mentions(sender, name) || begins(wanted, &words(sender).concat()))
}

/// `domain` is the one of the autofill line.
pub fn is_from(message: &Message, domain: Option<&str>, wanted: &str) -> bool {
    let wanted = wanted.trim();
    let sender = message.sender.as_ref().and_then(|sender| {
        let (name, address) = (sender.name.as_deref().and_then(|name| sent_by(name, wanted)), sent_by(&sender.address, wanted));
        if address == Some(true) { address } else { name.or(address) }
    });
    let site = domain.map(|domain| owns(domain, wanted));
    match (sender, site) {
        (Some(false), _) | (_, Some(false)) => false,
        (None, None) => mentions(&message.text, wanted),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use messages_core::{Handle, Service};

    #[test]
    fn who_a_message_is_from_goes_before_what_it_says() {
        const NUMBER: &str = "+34600000009";
        for (address, name, domain, text, wanted, expected) in [
            // The sender names it.
            ("Apple", None, None, "Your code", "apple", true),
            ("AppleID", None, None, "Your code", "Apple", true),
            ("Apple", None, None, "Your code", "Apple Account", true),
            ("PayPal", None, None, "Your code", "paypal", true),
            ("Apple", None, None, "Your code", "apple.com", true),
            (NUMBER, Some("Apple codes"), None, "Your code", "apple", true),
            ("noreply@apple.com", None, None, "Your code", "apple", true),
            // The site does.
            (NUMBER, None, Some("apple.com"), "Your code", "apple", true),
            (NUMBER, None, Some("idmsa.apple.com"), "Your code", "Apple Account", true),
            (NUMBER, None, Some("example.co.uk"), "Your code", "example", true),
            ("VERIFY", None, Some("apple.com"), "Your code", "apple", true),
            // Neither names anyone, and the text does.
            (NUMBER, None, None, "Your Apple Account code", "apple", true),
            ("22395", None, None, "Your Apple Account code", "apple", true),
            ("AUTHMSG", None, None, "Your Apple Account code", "apple", true),
            ("urn:biz:0a1b", None, None, "Your Apple Account code", "apple", true),
            (NUMBER, None, None, "Your code", "apple", false),
            (NUMBER, None, None, "Your Pineapple code", "apple", false),
            // Someone else is named, whatever the text says.
            ("Uber", None, None, "Not Apple? Your Apple code", "apple", false),
            ("Authy", None, None, "Your Apple code", "apple", false),
            ("Pineapple", None, None, "Your Apple code", "apple", false),
            (NUMBER, Some("Ana Ruiz"), None, "Your Apple code", "apple", false),
            (NUMBER, None, Some("example.com"), "Your Apple code", "apple", false),
            (NUMBER, None, Some("apple.example.com"), "Your Apple code", "apple", false),
            (NUMBER, None, Some("pineapple.com"), "Your Apple code", "apple", false),
            (NUMBER, None, Some("apple-login.com"), "Your Apple code", "apple", false),
            (NUMBER, None, Some("example.com"), "Your Apple code", "apple.com", false),
            ("ana@gmail.com", None, None, "Your Gmail code", "gmail", false),
            ("ana@example.com", None, None, "Your Apple code", "apple", false),
            // The two do not agree.
            ("Apple", None, Some("example.com"), "Your Apple code", "apple", false),
            ("Uber", None, Some("apple.com"), "Your Apple code", "apple", false),
            // By number, or by person.
            (NUMBER, None, None, "Your code", "+34600000009", true),
            (NUMBER, None, None, "Your code", "600 00 00 09", true),
            (NUMBER, None, None, "Call 600000001", "600000001", false),
            (NUMBER, Some("Ana Ruiz"), None, "Your code", "ana", true),
            (NUMBER, Some("Ana Ruiz"), None, "Your code", "600000009", true),
            ("ana@gmail.com", None, None, "Your code", "Ana@gmail.com", true),
        ] {
            let sender = Handle { address: address.into(), service: Service::Sms, name: name.map(Into::into), avatar: None };
            let message = Message { sender: Some(sender), text: text.into(), ..Message::default() };
            assert_eq!(is_from(&message, domain, wanted), expected, "{wanted} in {address}, {name:?}, {domain:?}, {text}");
        }
    }
}
