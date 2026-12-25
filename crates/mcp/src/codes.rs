//! Finds the verification code in a message. A number is one only when the message says so: a
//! word for a code has to stand right before or after it in the same clause. A message that
//! talks about codes and has a number elsewhere has none, since a wrong code costs a login
//! attempt and a missed one only a look at the message.

use std::ops::Range;
use std::sync::LazyLock;

use regex::Regex;

fn re(pattern: &str) -> Regex {
    Regex::new(pattern).expect("a valid pattern")
}

macro_rules! pattern {
    ($name:ident, $pattern:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| re($pattern));
    };
}

// The line iOS and Safari fill a code in from, which is the last one of the message:
// https://wicg.github.io/sms-one-time-codes/
pattern!(AUTOFILL, r"(?:^|\n)@[A-Za-z0-9.-]+\.[A-Za-z]{2,} #([A-Za-z0-9-]+)(?: [@%]\S+)?\s*$");
// Where that line names its site.
pattern!(SITE, r"(?:^|\n)[ \t]*@(\S+)[ \t]+#\S+(?:[ \t]+[@%]\S+)*\s*$");
pattern!(DOMAIN, r"^(?:[A-Za-z0-9](?:[A-Za-z0-9-]*[A-Za-z0-9])?\.)+[A-Za-z](?:[A-Za-z0-9-]*[A-Za-z0-9])$");
// The same anywhere else is an example of one.
pattern!(LIKE_AUTOFILL, r"(?m)^\s*@\S+\s+#.*$");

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
    \b(?:discount|promo\w*|coupon|voucher|gift(?:\s?card)?|zip|postal|area|country|dial(?:l?ing)?|booking|reservation|order|tracking|pick-?\s?up|collection|delivery|bar|qr|sort
        |referral|invite|invitation|error|status|source|dress|product|item|reference|customer|client|bank|branch|swift|tax|door|gate|lock|room|entry|wi-?fi)[\s-]?(?:codes?|passwords?|pin)\b
    | \bcode\s+of\s+conduct\b
    | \b(?:post|korting\w*|actie|bar|streep|qr-?|land|reserverings?|boekings?|bestel|afhaal|bezorg|track\w*|cadeau|vouchers?-?|coupon|fout|product|klant\w*|deur|poort|kamer|referentie)codes?\b
    | \bc[oó]digos?\s+(?:de\s+(?:la\s+)?)?(?:descuento|postal|promocional|promoci[oó]n|reserva|pedido|seguimiento|recogida|entrega|barras|qr|pa[ií]s|referido|referencia|invitaci[oó]n|localizador
        |error|producto|cliente|puerta|regalo|cup[oó]n)\b"
);

pattern!(
    KEYWORD,
    r"(?ix)
    \b(?:pass)?codes?\b | \b\w*(?:verificatie|beveiligings|bevestigings|inlog|toegangs|login|sms-?|pin-?|tan-?|activatie|activerings|controle|veiligheids)codes?\b
    | \bc[oó]digos?\b(?:\s+(?:de\s+(?:verificaci[oó]n|seguridad|acceso|confirmaci[oó]n|activaci[oó]n|autenticaci[oó]n|inicio\s+de\s+sesi[oó]n|un\s+solo\s+uso)|sms|temporal))?
    | \b(?:otp|pin|(?-i:TAN)|token|clave|contrase[nñ]a|password|wachtwoord)\b(?:\s+(?:temporal|provisional|de\s+un\s+solo\s+uso))?"
);

// In an advert a plain "code" is what the shop wants typed at the till.
pattern!(
    OFFER,
    r"(?i)\d\s?%|\b(?:off|discount|coupon|sale|save|checkout|descuento|dto|cup[oó]n|ahorra|oferta|rebajas|gratis|korting|actie|bespaar|win|gana|points?|puntos|punten|prize|premio|prijs|(?:for|a) free)\b"
);
pattern!(
    FOR_LOGIN,
    r"(?i)verif|\b(?:one-time|otp|2fa|security|log-?in|sign-?in|passcode|authenti\w+)\b|segurid|acceso|autentic|confirmaci|un solo uso|beveilig|inlog|toegang|eenmalig"
);

// Doors and parcels have codes too, and so do orders. A code in a message about one is for that,
// unless it says that it is for a login. "Access" and "security" do not say so: doors have those.
pattern!(
    PLACE,
    r"(?ix)\b(?:parcels?|packages?|lockers?|courier|driver|delivery|collect(?:ion|ed)?|pick(?:ed)?[\s-]?up|doors?|gates?|garage|building|entrance|apartment|reception|front\s+desk|alarm|key\s?(?:box|pad|safe)|lock\s?box|parking
        |paquetes?|taquilla|repartidor\w*|mensajero|entrega|recog\w+|puerta|edificio|garaje|apartamento|alarma|recepci[oó]n|buz[oó]n
        |pakket\w*|kluis\w*|bezorg\w*|levering|afhal\w*|ophal\w*|afhaal\w*|\w*deur|poort|gebouw|appartement|sleutelk\w+|receptie|slagboom)\b"
);
pattern!(ORDER, r"(?i)\b(?:orders?|pedidos?|bestelling\w*|bestelnummer|ordernummer|invoice|factura|factuur)\b");
pattern!(IN_ORDER_TO, r"(?i)\bin order (?:to|for)\b");
pattern!(
    FOR_LOGIN_ONLY,
    r"(?i)verif|\b(?:one-time|otp|2fa|two-factor|log(?:ging)?[ -]?in|sign(?:ing)?[ -]?in|authenti\w+|un solo uso|inici(?:o|ar) (?:de |la )?sesi[oó]n)\b|autentic|inlog|in te loggen|aan te melden|eenmalig"
);
pattern!(YEAR, r"^(?:199\d|20[0-4]\d)$");
pattern!(SENTENCE_END, r"[.!?;]\s");

// "Do we ever ask for your code? 1234": the word is there and the number is not a code.
pattern!(
    NO_VOUCH,
    r"(?ix)(?:
      \b(?:never|not|won'?t|don'?t|nunca|jam[aá]s|no|nooit|niet)\b[^.!?;]*\b(?:asks?|request\w*|pedi\w+|pide\w*|solicit\w+|vra\w+)\b[^.!?;]*
    | \bvra\w+\s+(?:\w+\s+)?(?:nooit|niet)\b[^.!?;]*
    | \b(?:forgot(?:ten)?|lost|olvid\w+|perdid\w+|vergeten|kwijt)\b(?:\s+\w+){0,3}
    | \b(?:questions?|help|problems?|trouble|issues?|support|dudas|ayuda|problemas|vragen|hulp|problemen)\s+(?:about|with|for|sobre|con|over|met|bij)(?:\s+\w+){0,2}
    | \b(?:old|previous|expired|vorige|oude)
    )\s*$"
);

// A login spoken of without any of the words above: then the number stands between two verbs.
pattern!(ENTER, r"(?i)\b(?:use|enter|type|usa|utiliza|introduce|ingresa|escribe|gebruik|voer|vul)\W+$");
pattern!(
    TO_LOG_IN,
    r"(?ix)^\s+(?:to|para|om)\s+(?:
      (?:(?:confirm\ and|finish|complete|te)\s+)?(?:log\ ?in|sign(?:ing)?\ ?in|logging\ in|inloggen|in\ te\ loggen|aan\ te\ melden|iniciar\ (?:la\ )?sesi[oó]n)\b
    | (?:verif\w+|authenti\w+|autenti\w+)(?:\W*$|\s*[.!;\n]|[^.!?;\n]*\b(?:accounts?|identity|log-?in|sign-?in|e-?mail|(?:phone|mobile|your)\ number|device|yourself|it['’]?s\ (?:really\ )?you|cuenta|identidad|correo|tel[eé]fono|m[oó]vil|dispositivo|identiteit|telefoon\w*|apparaat)\b)
    | [^.!?;\n]*\b(?:account|identiteit|e-?mail\w*|telefoon\w*|apparaat)\s+te\s+verifi[eë]ren\b
    )"
);

pattern!(NUMBERS, r"\+?\d+(?:[ \u{a0}.,:/()-]\d+)*");
pattern!(PREFIXED, r"\b[A-Z]{1,2}-\d{4,8}\b");
pattern!(LETTERS, r"\b[A-Z0-9]{3,6}[ -][A-Z0-9]{3,6}\b|\b[A-Za-z0-9]{4,10}\b");

pattern!(MONEY_BEFORE, r"(?i)(?:[€$£¥]|\b(?:eur|usd|gbp|euros?))\s?$");
pattern!(
    UNIT_AFTER,
    r"(?ix)^\s?(?:[€$£¥%°]|(?:eur|euros?|usd|gbp|dollars?|d[oó]lares|pounds?|cents?|points?|puntos|punten|mb|gb|kb|kwh|kcal|km|kg|m2|metros|meters?|steps|pasos|stappen|lines|l[ií]neas|regels|people|personas|personen|miles|millas
        |s|secs?|seconds?|segundos|seconden|min|mins|minutes|minutos|minuten|hours|horas|uur|h|days|d[ií]as|dagen|digits?|d[ií]gitos|cijfers)\b)"
);

/// What a number can be instead.
const OTHER_NOUN: &str = r"(?:order|purchase|pedido|compra|bestelling|bestelnummer|ordernummer|ref|reference|referencia|referentie|ticket|case|caso|invoice|factura|factuur|booking|reserva|reservering
    |flight|vuelo|vlucht|room|habitaci[oó]n|kamer|account|cuenta|rekening|card|tarjeta|kaart|pasje|localizador|expediente|contract|contrato|klantnummer|env[ií]o|shipment|parcel|pakket|package|paquete
    |tracking|gate|puerta|phone|mobile|tel[eé]fono|m[oó]vil|telefoon\w*|number|n[uú]mero|nummer|support|soporte|cliente|customer|helpline|helpdesk|klantenservice|service|servicio|hotline
    |balance|saldo|total|totaal|amount|importe|bedrag|price|precio|prijs|extension|year|a[nñ]o|jaar|date|fecha|datum)";

static NAMED_BEFORE: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r"(?ix)
        (?: (?:\b(?:{OTHER_NOUN}|ending|ends|terminada|terminado|acabada|eindigend|eindigt)(?:\s+(?:in|on|en|op|with|con|met))?
            | \b(?:n[uú]mero|number|nummer|nr|no|n[ºo°])\s+(?:de\s+)?{OTHER_NOUN}) [\s.:\#ºn°-]*
          | \b(?:call|ring|dial|phone|tel|t[eé]l[eé]fono|telefoon|llama|llame|ll[aá]manos|bel|text|reply|send|env[ií]a|responde|stuur)(?:\s+(?:us|me|to|at|on|al|a|naar|ons|met|stop|baja|no))*[\s.:]*
          | \b(?:to|al|naar)[\s:]+
          | [•\#] | \*\s | \bx ) $"
    ))
});

/// "your order is", "saldo:": the number after it is that and not the code spoken of before.
static OTHER_SUBJECT: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(r"(?ix)\b{OTHER_NOUN}(?:\s+(?:number|n[uú]mero|nummer|nr|no|id))?\W+(?:(?:is|es|are|son)\W+)?$"))
});
/// "for your order is": the noun belongs to the code.
static OF_THE_CODE: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r"(?ix)\b(?:for|of|to|para|de|del|voor|van)\s+(?:[\w'-]+\s+){{0,3}}{OTHER_NOUN}(?:\s+(?:is|es)\b|\W)\W*$"
    ))
});

// Between the word and the number, when nothing else is.
pattern!(
    ONLY_JOINS,
    r#"(?i)^[\s:=#*"'“”«»<>()\[\]\p{Pd}]*(?:(?:is|es|are|son|luidt|number|n[uú]mero|nummer|sms|n[ºo°])[\s:=#*"'“”«»<>()\[\]\p{Pd}]+)*$"#
);
pattern!(JOINED, r#"(?i)(?:[:=]|\b(?:is|es|luidt|zijn|are|son))[\s#*"'“”«»<>()\[\]]*$"#);
// "expires at:", "sent to:", "changed:".
pattern!(
    OTHER_VERB,
    r"(?i)\b(?:at|on|by|to|from|until|till|hasta|vence|caduca|geldig|tot|aan|sent|expires?(?: in)?|arrives? in|changed|reset|updated|expired|blocked|accepted|cambiad[ao]|restablecid[ao]|caducad[ao]|gewijzigd|verlopen)[\s:]*$"
);
// Another subject takes over.
pattern!(CLAUSE_END, r"(?i)[.!?;]\s|,\s|\s\p{Pd}\s|\b(?:and|but|or|y|pero|maar|en (?:je|jouw|uw|het|de|ons|onze))\b");

// "is your Example verification", "as the", " - your": what stands between a number and the word for it.
pattern!(
    NAMES_IT,
    r#"(?i)^[*"'”»)\]]*\s*(?:(?:is|es|=|\p{Pd})\s+(?:the|your|a|an|tu|su|el|la|un|una|je|jouw|uw|de|het|een)\s+|(?:as|como|als)\s+(?:(?:the|your|a|an|tu|su|el|la|je|jouw|uw|de|het|een)\s+)?)(?:[\w'’.&+-]+\s+){0,4}$"#
);
static OTHER_WORDS: LazyLock<Regex> = LazyLock::new(|| {
    re(&format!(
        r"(?ix)\b(?:{OTHER_NOUN}|for|with|of|to|in|on|and|or|but|not|para|con|del|por|y|o|voor|met|van|om|niet|last|old|previous|expired|anterior|[uú]ltim[ao]|vorige|oude|laatste)\b"
    ))
});

/// How surely the words around it make a number the code.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Tie {
    /// "code for your account is: X", "X is your code", "use X to log in".
    Said,
    /// "code: X".
    Next,
}

struct Candidate {
    code: String,
    at: Range<usize>,
    /// The word before it says it is something else.
    named: bool,
}

fn blank(text: &str, pattern: &Regex) -> String {
    pattern.replace_all(text, |found: &regex::Captures<'_>| " ".repeat(found[0].len())).into_owned()
}

fn mixed(group: &str) -> bool {
    group.bytes().any(|b| b.is_ascii_digit()) && group.bytes().any(|b| b.is_ascii_alphabetic())
}

/// The code `written` stands for, as it goes in the login field: 4 to 8 digits, in groups or
/// not, or letters and digits together, in one group of 4 to 10 or two of 3 to 6 in capitals.
/// Nothing else gets out of this file, so a code can never carry a sentence.
fn token(written: &str) -> Option<String> {
    let groups: Vec<&str> = written.split(['-', ' ', '\u{a0}']).collect();
    let all = groups.concat();
    let digits = all.bytes().filter(u8::is_ascii_digit).count();
    let one_mark =
        written.chars().filter(|c| !c.is_ascii_alphanumeric()).collect::<std::collections::HashSet<_>>().len() <= 1;
    if digits == 0 || !one_mark || !all.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    if digits == all.len() {
        let grouped =
            groups.len() == 1 || (groups.len() <= 4 && groups.iter().all(|group| (2..=4).contains(&group.len())));
        return (grouped && (4..=8).contains(&all.len())).then_some(all);
    }
    match groups.as_slice() {
        [one] => (4..=10).contains(&one.len()).then_some(all),
        [first, second]
            if [first, second].iter().all(|group| (3..=6).contains(&group.len()))
                && !all.bytes().any(|b| b.is_ascii_lowercase()) =>
        {
            // A dash is part of what the site shows. A space only makes it easier to read, and
            // can as well stand between a code and a word, unless both look like half of one.
            if written.contains('-') {
                return Some(written.to_owned());
            }
            (first.len() == second.len() && mixed(first) && mixed(second)).then_some(all)
        }
        _ => None,
    }
}

/// Everything written like a code, each whole: a number of more groups than a code has is no
/// code, and neither is a piece of it.
fn candidates(text: &str) -> Vec<Candidate> {
    let mut found: Vec<Candidate> = Vec::new();
    let mut taken: Vec<Range<usize>> = Vec::new();
    let mut take = |at: Range<usize>, code: Option<String>| {
        if taken.iter().any(|one| one.start < at.end && at.start < one.end) {
            return;
        }
        taken.push(at.clone());
        let (before, after) = (&text[..at.start], &text[at.end..]);
        // `*1234*` is bold and `*1234` the end of a card number.
        let card = before.ends_with('*') && !after.starts_with('*');
        if !card && !MONEY_BEFORE.is_match(before) && !UNIT_AFTER.is_match(after) {
            found.extend(code.map(|code| Candidate { code, at, named: NAMED_BEFORE.is_match(before) }));
        }
    };
    for prefixed in PREFIXED.find_iter(text) {
        let digits = prefixed.as_str().split('-').next_back().unwrap_or_default();
        take(prefixed.range(), token(digits));
    }
    // Part of something longer: `v2-1234`, `a/1234`, `1234=`.
    let part = |at: &Range<usize>| {
        let word = |c: Option<char>| c.is_some_and(|c| c.is_alphanumeric() || c == '_');
        let mark = |c: Option<char>| c.is_some_and(|c| matches!(c, '-' | '/' | '+' | '_' | '=' | '.' | ':'));
        let (mut before, mut after) = (text[..at.start].chars().rev(), text[at.end..].chars());
        let (last, next) = (before.next(), after.next());
        // `code:1234` and `code=1234` are only written tight.
        let tight = matches!(last, Some(':' | '='));
        word(last)
            || word(next)
            || (mark(last) && before.next().is_some_and(|c| if tight { c.is_numeric() } else { c.is_alphanumeric() }))
            || (mark(next) && word(after.next()))
    };
    for letters in LETTERS.find_iter(text) {
        let written = letters.as_str();
        if !mixed(written) || part(&letters.range()) {
            continue;
        }
        let whole = token(written);
        if whole.is_some() || !written.contains(' ') {
            take(letters.range(), whole);
            continue;
        }
        for group in written.split(' ').filter(|group| mixed(group)) {
            let start = letters.start() + written.find(group).unwrap_or(0);
            take(start..start + group.len(), token(group));
        }
    }
    for run in NUMBERS.find_iter(text) {
        let whole = !part(&run.range()) && !run.as_str().starts_with('+');
        take(run.range(), if whole { token(run.as_str()) } else { None });
    }
    found
}

fn tie(text: &str, one: &Candidate, words: &[Range<usize>]) -> Option<Tie> {
    let after = &text[one.at.end..];
    let to_word = |word: &Range<usize>| {
        if word.end <= one.at.start {
            let gap = &text[word.end..one.at.start];
            if NO_VOUCH.is_match(&text[..word.start]) {
                return None;
            }
            if ONLY_JOINS.is_match(gap) {
                return Some(Tie::Next);
            }
            if one.named {
                return None;
            }
            let other = CLAUSE_END.is_match(gap)
                || OTHER_VERB.is_match(gap)
                || (OTHER_SUBJECT.is_match(gap) && !OF_THE_CODE.is_match(gap));
            return (JOINED.is_match(gap) && !other).then_some(Tie::Said);
        }
        let gap = text.get(one.at.end..word.start)?;
        (!one.named && NAMES_IT.is_match(gap) && !OTHER_WORDS.is_match(gap)).then_some(Tie::Said)
    };
    let to_login = (ENTER.is_match(&text[..one.at.start]) && TO_LOG_IN.is_match(after) && !PLACE.is_match(text))
        .then_some(Tie::Said);
    words.iter().filter_map(to_word).chain(to_login).max()
}

/// Whether the message has the number for a door, a parcel or an order, or as a year. A login
/// spoken of in the same sentence outweighs that.
fn for_something_else(text: &str, one: &Candidate) -> bool {
    let start = SENTENCE_END.find_iter(&text[..one.at.start]).last().map_or(0, |end| end.end());
    let end = CLAUSE_END.find(&text[one.at.end..]).map_or(text.len(), |end| one.at.end + end.start());
    let sentence = SENTENCE_END.find(&text[one.at.end..]).map_or(text.len(), |end| one.at.end + end.start());
    let clause = blank(&text[start..end], &IN_ORDER_TO);
    (PLACE.is_match(text) || ORDER.is_match(&clause) || YEAR.is_match(&one.code))
        && !FOR_LOGIN_ONLY.is_match(&text[start..sentence])
}

/// Longer than any text message a service sends. More is someone's story, and slow to read.
const LONGEST: usize = 2000;

/// The site named by the autofill line that `written` ends in, `@apple.com #123456`. None when
/// that is not a domain and nothing else. `written` is the text as it was sent: with characters
/// taken out, what is left can be the domain of another site.
pub fn site(written: &str) -> Option<String> {
    let line = SITE.captures(written)?;
    DOMAIN.is_match(&line[1]).then(|| line[1].to_owned())
}

/// The code `text` was sent for, if it says that it was sent for one. As it goes in the login
/// field: `123-456` is `123456`, and `G-123456` is too.
pub fn find(text: &str) -> Option<String> {
    if text.len() > LONGEST || TAPBACK_TEXT.is_match(text) {
        return None;
    }
    if let Some(line) = AUTOFILL.captures(text)
        && let Some(code) = token(&line[1])
    {
        return Some(code);
    }
    let text = blank(&blank(&blank(text, &LIKE_AUTOFILL), &LINK), &OTHER_CODE);
    let offer = OFFER.is_match(&text);
    let for_login = |word: &Range<usize>| {
        let before = text[..word.start].char_indices().rev().nth(24).map_or(0, |(at, _)| at);
        FOR_LOGIN.is_match(&text[before..word.end])
    };
    let words: Vec<Range<usize>> =
        KEYWORD.find_iter(&text).map(|word| word.range()).filter(|word| !offer || for_login(word)).collect();
    let tied: Vec<(Tie, Candidate)> = candidates(&text)
        .into_iter()
        .filter(|one| !for_something_else(&text, one))
        .filter_map(|one| Some((tie(&text, &one, &words)?, one)))
        .collect();
    let surest = tied.iter().map(|(tie, _)| *tie).max()?;
    let mut best = tied.into_iter().filter(|(tie, _)| *tie == surest).map(|(_, one)| one.code);
    let code = best.next()?;
    // "Code 1234, code 5678": nothing here can tell which one counts.
    best.all(|other| other == code).then_some(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_the_site_of_an_autofill_line() {
        for (line, domain) in [
            ("", None),
            ("@apple.com #123456", Some("apple.com")),
            ("@Example-Login.co.uk #123456", Some("Example-Login.co.uk")),
            ("@idmsa.apple.com #123456 %apple.com", Some("idmsa.apple.com")),
            ("@xn--exmple-cua.com #123456", Some("xn--exmple-cua.com")),
            ("@example.com #------", Some("example.com")),
            ("@example.com  #123456 \n", Some("example.com")),
            ("@example.com #123456\nThat was an example.", None),
            // Not a domain, or not only one.
            ("@ex\u{e4}mple.com #123456", None),
            ("@exam\u{fffc}ple.com #123456", None),
            ("@example.com\u{fffc} #123456", None),
            ("\u{fffc}@example.com #123456", None),
            ("@exam\u{200b}ple.com #123456", None),
            ("@exam\u{fffd}ple.com #123456", None),
            ("@example.com:8080 #123456", None),
            ("@example.com/login #123456", None),
            ("@example.com%apple.com #123456", None),
            ("@ana@example.com #123456", None),
            ("@example.com. #123456", None),
            ("@.example.com #123456", None),
            ("@-example.com #123456", None),
            ("@example #123456", None),
            ("@192.168.1.1 #123456", None),
        ] {
            assert_eq!(site(&format!("Your code is 123456\n{line}")).as_deref(), domain, "{line:?}");
        }
    }

    #[test]
    fn only_what_looks_like_a_code_gets_out() {
        for (written, code) in [
            ("123456", Some("123456")),
            ("123-456", Some("123456")),
            ("12 34 56 78", Some("12345678")),
            ("AB12-CD34", Some("AB12-CD34")),
            ("AB12 CD34", Some("AB12CD34")),
            ("a1b2c3d4e5", Some("a1b2c3d4e5")),
            ("123", None),
            ("123456789", None),
            ("1 2 3 4", None),
            ("12-34 56", None),
            ("----", None),
            ("", None),
            ("HELLO", None),
            ("a1b2c3d4e5f", None),
            ("send 1234", None),
            ("SEND 1234", None),
            ("send-1234", None),
            ("rm -r4", None),
            ("1234\n", None),
            ("١٢٣٤", None),
        ] {
            assert_eq!(token(written).as_deref(), code, "{written:?}");
        }
    }
}
