//! Finds the verification code in a message, and leaves alone every other number in it.

use std::ops::Range;
use std::sync::LazyLock;

use regex::Regex;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Code {
    /// As it goes in the login field: `123-456` is `123456`, and `G-123456` is too.
    pub code: String,
    /// The site named by an autofill line, `@apple.com #123456`.
    pub domain: Option<String>,
}

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a valid pattern")
}

macro_rules! pattern {
    ($name:ident, $pattern:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| re($pattern));
    };
}

// The line iOS and Safari fill a code in from: https://wicg.github.io/sms-one-time-codes/
pattern!(AUTOFILL, r"(?m)^@([A-Za-z0-9.-]+\.[A-Za-z]{2,}) #([A-Za-z0-9-]{4,12})(?: [@%]\S+)?\s*$");
pattern!(LINK, r"(?i)(?:https?://|www\.)\S+|\b[\w.-]+\.[a-z]{2,}/\S*|\S+@\S+\.[a-z]{2,}");

// How a tapback from a phone without iMessage arrives: as a text that quotes the message.
pattern!(
    TAPBACK_TEXT,
    r#"(?ix)^\W*(?:(?:liked|loved|disliked|laughed\s+at|emphasi[sz]ed|questioned|reacted\s.{1,12}\sto|removed\s.{1,30}\sfrom
        |le\s+(?:gust[oó]|encant[oó])|me\s+(?:gusta|encanta)|no\s+le\s+gust[oó]|reaccion[oó]\s.{1,20}|se\s+ri[oó]\s+de|destac[oó]
        |vond|vindt|reageerde\s.{1,20})\s*[“"„«])"#
);

// What else is called a code. Blanked out, so the word does not vouch for the number beside it.
pattern!(
    OTHER_CODE,
    r"(?ix)
    \b(?:discount|promo\w*|coupon|voucher|gift|zip|postal|area|country|booking|reservation|order|tracking|pick-?\s?up|collection|delivery|bar|qr|sort|referral|invite|invitation)[\s-]?codes?\b
    | \b(?:post|korting\w*|actie|bar|streep|qr-?|land|reserverings?|boekings?|bestel|afhaal|bezorg|track\w*|cadeau|vouchers?-?|coupon)codes?\b
    | \bc[oó]digos?\s+(?:de\s+)?(?:descuento|postal|promocional|promoci[oó]n|reserva|pedido|seguimiento|recogida|entrega|barras|qr|pa[ií]s|referido|invitaci[oó]n|localizador)\b"
);

pattern!(
    KEYWORD,
    r"(?ix)
    \b(?:pass)?codes?\b | \b\w*(?:verificatie|beveiligings|bevestigings|inlog|toegangs|login|sms-?|pin-?|tan-?|activatie|controle|veiligheids)codes?\b
    | \bc[oó]digos?\b | \b(?:otp|pin|(?-i:TAN)|token|clave|contrase[nñ]a|password|wachtwoord)\b"
);

// An advert: a code with letters in it is what the shop wants typed at the till.
pattern!(OFFER, r"(?i)\d\s?%|\b(?:off|discount|descuento|dto|korting|oferta|rebajas|gratis)\b");

// A login spoken of without any of the words above: then the number has to follow a verb.
pattern!(LOGIN, r"(?i)\b(?:verif\w+|log ?in|sign ?in|logging in|inloggen|in te loggen|aan te melden|iniciar sesi[oó]n|autenti\w+|authenti\w+)\b");
pattern!(ENTER, r"(?i)\b(?:use|enter|type|usa|utiliza|introduce|ingresa|escribe|gebruik|voer|vul)\W+$");

pattern!(NUMBERS, r"\+?\d+(?:[ \u{a0}.,:/()-]\d+)*");
pattern!(PREFIXED, r"\b[A-Z]{1,2}-(\d{4,8})\b");
pattern!(LETTERS, r"\b[A-Z0-9]{3,10}(?:-[A-Z0-9]{3,6})?\b");
pattern!(MIXED, r"\b[A-Za-z0-9]{5,10}\b");

pattern!(MONEY_BEFORE, r"(?i)(?:[€$£¥]|\b(?:eur|usd|gbp|euros?))\s?$");
pattern!(
    UNIT_AFTER,
    r"(?ix)^\s?(?:[€$£¥%°]|(?:eur|euros?|usd|gbp|dollars?|d[oó]lares|pounds?|cents?|points?|puntos|punten|mb|gb|kb|kwh|kcal|km|kg|m2|metros|meters?|steps|pasos|stappen|lines|l[ií]neas|regels|people|personas|personen|miles|millas|min|mins|minutes|minutos|minuten|hours|horas|uur|h)\b)"
);
// The word before a number that says what it is.
pattern!(
    NAMED_BEFORE,
    r"(?ix)
    (?: (?:\b(?:order|pedido|bestelling|bestelnummer|ordernummer|ref|reference|referencia|referentie|ticket|case|caso|invoice|factura|factuur|booking|reserva|reservering|flight|vuelo|vlucht|room|habitaci[oó]n|kamer
            |account|cuenta|rekening|card|tarjeta|kaart|pasje|ending|ends|terminada|terminado|acabada|eindigend|eindigt|localizador|expediente|contract|contrato|klantnummer|env[ií]o|shipment|pakket|package|paquete|gate|puerta)
          (?:\s+(?:in|on|en|op|with|con|met))?
        | \b(?:n[uú]mero|number|nummer|nr|no|n[ºo°])\s+(?:de\s+)?(?:order|pedido|cuenta|tarjeta|cliente|referencia)) [\s.:\#ºn°-]*
      | \b(?:call|ring|dial|phone|tel|t[eé]l[eé]fono|telefoon|llama|llame|ll[aá]manos|bel|text|reply|send|env[ií]a|responde|stuur)(?:\s+(?:us|me|to|at|on|al|a|naar|ons|met|stop|baja|no))*[\s.:]*
      | \b(?:to|al|naar)\s+
      | [*•]\s? | \bx ) $"
);

pattern!(ONLY_JOINS, r"(?i)^\W*(?:(?:is|es|are|son|luidt|number|n[uú]mero|nummer|sms|no|n[ºo°])\W+)*$");
pattern!(JOINED, r"(?i)(?:[:=]|\b(?:is|es|luidt|zijn|are|son))\W*$");
pattern!(IS, r"(?i)^\W*(?:is|es|=|as|como|als)\b");
pattern!(SENTENCE_END, r"[.!?]\s");

/// Longer than any text message a service sends. More is someone's story, and slow to read.
const LONGEST: usize = 2000;
/// How far from the word a number can be. Four digits are many other things as well.
const NEAR: usize = 80;
const NEAR_SHORT: usize = 25;

/// How surely the words around it make a number the code.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Bond {
    /// In the same sentence as the word.
    Near,
    /// "code for your account is: X", "X is your code".
    Said,
    /// "code: X".
    Next,
}

struct Candidate {
    code: String,
    at: Range<usize>,
    digits: bool,
}

impl Candidate {
    fn year(&self) -> bool {
        self.digits && self.code.len() == 4 && matches!(&self.code[..2], "19" | "20")
    }

    fn date(&self) -> bool {
        let part = |range: Range<usize>| self.code[range].parse::<u32>().unwrap_or(0);
        self.digits && self.code.len() == 8 && matches!(&self.code[..2], "19" | "20") && (1..=12).contains(&part(4..6)) && (1..=31).contains(&part(6..8))
    }
}

fn blank(text: &str, pattern: &Regex) -> String {
    pattern.replace_all(text, |found: &regex::Captures<'_>| " ".repeat(found[0].len())).into_owned()
}

/// The groups of one run of digits that can be a code: `+34 612 34 56 78`, `1.234,56` and
/// `22-12-2026` have none.
fn from_run(text: &str, run: Range<usize>) -> Vec<Candidate> {
    let written = &text[run.clone()];
    if written.starts_with('+') {
        return Vec::new();
    }
    let mut groups: Vec<Range<usize>> = Vec::new();
    for (at, c) in written.char_indices().filter(|(_, c)| c.is_ascii_digit()) {
        match groups.last_mut() {
            Some(group) if group.end == at => group.end = at + c.len_utf8(),
            _ => groups.push(at..at + 1),
        }
    }
    let whole = |group: &Range<usize>| Candidate { code: written[group.clone()].to_owned(), at: run.start + group.start..run.start + group.end, digits: true };
    let separators: Vec<&str> = groups.windows(2).map(|pair| &written[pair[0].end..pair[1].start]).collect();
    let sizes: Vec<usize> = groups.iter().map(Range::len).collect();
    let spaced = |separator: &&str| matches!(*separator, " " | "\u{a0}");
    match sizes.as_slice() {
        [3, 3] | [4, 4] if spaced(&separators[0]) || separators[0] == "-" => {
            let code = groups.iter().map(|group| &written[group.clone()]).collect();
            vec![Candidate { code, at: run, digits: true }]
        }
        [_] => groups.iter().map(whole).filter(|one| (4..=8).contains(&one.code.len())).collect(),
        // Nine digits in groups are a phone number, unless one of the groups is most of a code already.
        several if separators.iter().all(spaced) && (several.iter().sum::<usize>() < 9 || several[0] >= 6) => {
            groups.iter().map(whole).filter(|one| (4..=8).contains(&one.code.len())).take(1).collect()
        }
        _ => Vec::new(),
    }
}

fn candidates(text: &str) -> Vec<Candidate> {
    let mut found: Vec<Candidate> = PREFIXED
        .captures_iter(text)
        .map(|found| Candidate { code: found[1].to_owned(), at: found.get(0).expect("the match").range(), digits: true })
        .collect();
    let inside = |found: &[Candidate], at: &Range<usize>| found.iter().any(|one| one.at.start < at.end && at.start < one.at.end);
    let word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
    for run in NUMBERS.find_iter(text) {
        let glued = word(text[..run.start()].chars().next_back()) || word(text[run.end()..].chars().next());
        if glued || inside(&found, &run.range()) {
            continue;
        }
        found.extend(from_run(text, run.range()));
    }
    for letters in LETTERS.find_iter(text).chain(MIXED.find_iter(text)) {
        let written = letters.as_str();
        let mixed = written.bytes().any(|b| b.is_ascii_digit()) && written.bytes().any(|b| b.is_ascii_alphabetic());
        let joined = |c: Option<char>| c.is_some_and(|c| matches!(c, '-' | '/' | '+' | '_' | '='));
        let part = joined(text[..letters.start()].chars().next_back()) || joined(text[letters.end()..].chars().next());
        if mixed && !part && written.len() >= 4 && !inside(&found, &letters.range()) {
            found.push(Candidate { code: written.to_owned(), at: letters.range(), digits: false });
        }
    }
    found.retain(|one| {
        let (before, after) = (&text[..one.at.start], &text[one.at.end..]);
        !MONEY_BEFORE.is_match(before) && !UNIT_AFTER.is_match(after) && !NAMED_BEFORE.is_match(before)
    });
    found
}

fn bond(text: &str, one: &Candidate, words: &[Range<usize>]) -> Option<(Bond, usize)> {
    let bound = |word: &Range<usize>| {
        if word.end <= one.at.start {
            let gap = &text[word.end..one.at.start];
            let bond = if ONLY_JOINS.is_match(gap) {
                Bond::Next
            } else if SENTENCE_END.is_match(gap) {
                return None;
            } else if JOINED.is_match(gap) {
                Bond::Said
            } else {
                Bond::Near
            };
            return Some((bond, gap.len()));
        }
        let gap = text.get(one.at.end..word.start)?;
        if SENTENCE_END.is_match(gap) {
            return None;
        }
        Some((if IS.is_match(gap) { Bond::Said } else { Bond::Near }, gap.len()))
    };
    // The closest of the surest.
    let best = words.iter().filter_map(bound).max_by_key(|(bond, gap)| (*bond, std::cmp::Reverse(*gap)))?;
    let near = one.digits && !one.year() && !one.date() && best.1 <= if one.code.len() == 4 { NEAR_SHORT } else { NEAR };
    (near || best.0 >= Bond::Said).then_some(best)
}

/// The code `text` was sent for, if it was sent for one.
pub fn find(text: &str) -> Option<Code> {
    if text.len() > LONGEST || TAPBACK_TEXT.is_match(text) {
        return None;
    }
    if let Some(line) = AUTOFILL.captures_iter(text).last() {
        let written = &line[2];
        let bare = written.replace('-', "");
        let code = if bare.bytes().all(|b| b.is_ascii_digit()) { bare } else { written.to_owned() };
        return Some(Code { code, domain: Some(line[1].to_lowercase()) });
    }
    let text = blank(&blank(text, &LINK), &OTHER_CODE);
    let words: Vec<Range<usize>> = KEYWORD.find_iter(&text).map(|word| word.range()).collect();
    let mut found = candidates(&text);
    if OFFER.is_match(&text) {
        found.retain(|one| one.digits);
    }
    let code = |one: &Candidate| Code { code: one.code.clone(), domain: None };
    if words.is_empty() {
        return (LOGIN.is_match(&text)).then(|| found.iter().find(|one| one.digits && ENTER.is_match(&text[..one.at.start])).map(code))?;
    }
    let rank = |bond: Bond, gap: usize, one: &Candidate| (bond, std::cmp::Reverse((if bond == Bond::Near { gap } else { 0 }, one.at.start)));
    let best = found.iter().filter_map(|one| bond(&text, one, &words).map(|(bond, gap)| (rank(bond, gap, one), one))).max_by_key(|(rank, _)| *rank);
    if let Some((_, one)) = best {
        return Some(code(one));
    }
    // "Do not share this code. 123456": nothing else in the message it could be.
    found.retain(|one| one.digits && one.code.len() >= 5 && !one.date());
    match found.as_slice() {
        [only] => Some(code(only)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_the_code_in_what_services_send() {
        for (text, code) in [
            ("Your Apple Account code is: 123456. Don't share it with anyone.", "123456"),
            ("Your Apple Account Code is: 123456. Don't share it with anyone.\n@apple.com #123456 %apple.com", "123456"),
            ("Your Apple ID Code is: 004512. Don't share it with anyone.", "004512"),
            ("Tu código de la cuenta de Apple es: 123456. No lo compartas con nadie.", "123456"),
            ("Je Apple Account-code is: 123456. Deel deze code met niemand.", "123456"),
            ("Apple Account code: 123456. Do not share it.\n\n@idmsa.apple.com #123456 %apple.com", "123456"),
            ("G-123456 is your Google verification code.", "123456"),
            ("G-123456 es tu código de verificación de Google.", "123456"),
            ("FB-48213 is your Facebook confirmation code", "48213"),
            ("Your WhatsApp code: 123-456\n\nYou can also tap on this link to verify your phone: v.whatsapp.com/123456\n\nDon't share this code with others", "123456"),
            ("Your code is 123 456", "123456"),
            ("1234 5678 is your one-time password", "12345678"),
            ("Your Uber code is 4821. Never share this code. Reply STOP ALL to +34 600 11 22 33 to unsubscribe.", "4821"),
            ("<#> Your ExampleApp code is: 7391 FA+9qCX9VSu", "7391"),
            ("<#> 739164 is your verification code. FA+9qCX9VSu", "739164"),
            ("Enter this code to log in:\n\n83120", "83120"),
            ("Use 550123 to verify your Instagram account.", "550123"),
            ("Never share this code with anyone. 550123", "550123"),
            ("Your login code is A7K9Q2", "A7K9Q2"),
            ("Your security code: 7f3k9x", "7f3k9x"),
            ("Verification code: AB12-CD34", "AB12-CD34"),
            ("Your PIN is 2024", "2024"),
            ("Your code is 123456 and expires at 14:30 on 22/12/2026.", "123456"),
            ("Your code is 123456. Valid for 10 minutes. Questions? Call 900 123 456", "123456"),
            ("Your code 123456 900 123 456", "123456"),
            ("Your code for the card ending in 4417 is 902133", "902133"),
            ("Código 884213 para autorizar el pago de 1.234,56 EUR en AMAZON con tu tarjeta *4417", "884213"),
            ("BBVA: Compra de 1500 EUR el 22-12-2026. Tu clave de un solo uso es 884213", "884213"),
            ("Tu código de verificación es: 7731", "7731"),
            ("Usa 551200 como código de acceso", "551200"),
            ("Usa 551200 para iniciar sesión en tu cuenta", "551200"),
            ("551200 es tu contraseña temporal. No la compartas.", "551200"),
            ("Je verificatiecode is 662301", "662301"),
            ("DigiD: uw sms-code is 662301. Geef deze code aan niemand.", "662301"),
            ("Gebruik 662301 om in te loggen bij bol.", "662301"),
            ("Je beveiligingscode voor PayPal is: 662301. Deze code verloopt over 10 minuten.", "662301"),
            ("Your order 556677 is waiting. Confirm it with code 1290", "1290"),
        ] {
            assert_eq!(find(text).map(|found| found.code).as_deref(), Some(code), "{text}");
        }
    }

    #[test]
    fn a_tapback_in_words_is_not_the_message_it_quotes() {
        for text in [
            "Liked “Your code is 123456”",
            "Loved \"Your Apple Account code is: 123456. Don't share it with anyone.\"",
            "Laughed at “Your code is 123456”",
            "Reacted 👍 to “Your code is 123456”",
            "Removed a heart from “Your code is 123456”",
            "Le gustó “Tu código es 123456”",
            "Reageerde met 👍 op “Je code is 123456”",
        ] {
            assert_eq!(find(text), None, "{text}");
        }
    }

    #[test]
    fn names_the_site_of_an_autofill_line() {
        let found = find("Your Apple Account code is: 123456.\n\n@apple.com #123456 %apple.com").unwrap();
        assert_eq!(found, Code { code: "123456".into(), domain: Some("apple.com".into()) });
        assert_eq!(find("@example.com #AB12CD").unwrap().code, "AB12CD");
        assert_eq!(find("Your code is 123456").unwrap().domain, None);
    }

    #[test]
    fn leaves_every_other_number_alone() {
        for text in [
            "Call me at +34 612 34 56 78",
            "Lost the code? Call 900 123 456",
            "Lost the code? Call 11850",
            "The code did not arrive, ring 612345678 or 0612 345678",
            "We never ask for your password. Phone 01632 960983",
            "You spent 1234 EUR at the store with your PIN",
            "PIN accepted for €4500",
            "Password changed. Balance: 12.345,67 EUR",
            "Contraseña cambiada el 22-12-2026 a las 14:30",
            "Your password was changed in 2026",
            "Your password was changed on 20261222",
            "Sale! Use discount code SAVE2026 before 31/12",
            "20% off with promo code 55667",
            "Usa el código de descuento 55667 en tu compra",
            "¡Solo hoy! +100% de datos y -50% en tu tarifa. Llama y di el codigo: 25XMAS +info en example.com",
            "Bezorging naar postcode 1012 AB",
            "Código postal 35001",
            "Your booking code is ABC123",
            "Recoge tu paquete con el código de recogida 445566",
            "Your order 123456 has shipped",
            "Tu pedido 123456 está en camino",
            "Password reset for account ending in 4417",
            "Verify your account at https://example.com/verify?code=123456",
            "I pushed the code, 4500 lines of it",
            "es tan fácil como llegar a las 12345",
            "See you at 1430?",
            "Happy 2026!",
            "123456",
            "No code yet",
            "",
        ] {
            assert_eq!(find(text), None, "{text}");
        }
    }
}
