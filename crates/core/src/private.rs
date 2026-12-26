//! What a log may hold of people and their messages: a mark that tells two apart, never who they are.

use std::fmt::Display;
use std::hash::{BuildHasher, RandomState};
use std::net::IpAddr;
use std::sync::LazyLock;

use regex::Regex;

/// Drawn anew by each run: a phone number is short enough to be found from a plain hash of it.
static KEYS: LazyLock<RandomState> = LazyLock::new(RandomState::new);

/// The digits in a row, spaced or not, that are taken for a phone number.
const PHONE_DIGITS: usize = 7;

/// `id` (a chat's or message's guid, an address) as a log shows it, the same throughout one run.
pub fn tag(id: &str) -> String {
    format!("#{:08x}", KEYS.hash_one(id) as u32)
}

/// Where a link goes, without what it says there.
pub fn link(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(url) => url.host_str().map_or_else(|| format!("{} link", url.scheme()), str::to_owned),
        Err(_) => "link".to_owned(),
    }
}

/// An error as a log shows it. Servers name chats and addresses in theirs, and a parser quotes the
/// text it could not read. A path names a file the user or a friend named.
pub fn scrub(error: impl Display) -> String {
    let text = error.to_string();
    // To the last quote: what is quoted can hold quotes of its own.
    let text = match (text.find('"'), text.rfind('"')) {
        (Some(from), Some(to)) if from < to => format!("{}\"..\"{}", &text[..from], &text[to + 1..]),
        (Some(from), _) => format!("{}\"..", &text[..from]),
        _ => text,
    };
    let text = scrub_paths(&text);
    scrub_phones(&text.split_inclusive(char::is_whitespace).map(scrub_word).collect::<String>())
}

/// Leaves `[path]` of each path from a root, with the extension of its file. A file's name can hold
/// spaces and colons, so a path lasts to the last colon that a reason can follow, or to the end.
fn scrub_paths(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = path_start(rest) {
        let tail = &rest[start..];
        let end = tail.rfind(": ").filter(|colon| extension(&tail[colon + 2..]).is_empty()).unwrap_or(tail.len());
        out.push_str(&rest[..start]);
        out.push_str("[path]");
        out.push_str(extension(&tail[..end]));
        rest = &tail[end..];
    }
    out + rest
}

fn path_start(text: &str) -> Option<usize> {
    static PATH: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)(?:^|[^\w/.~%-])(file:/|~?/[^\s/]|[a-z]:[\\/][^/]|\\\\\w)").expect("a pattern")
    });
    Some(PATH.captures(text)?.get(1)?.start())
}

/// `.caf` of what ends in it, with whatever closes the path after it left out.
fn extension(path: &str) -> &str {
    static EXTENSION: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"[^\s./\\](\.[A-Za-z0-9]{1,5})[^\w./\\]*$").expect("a pattern"));
    EXTENSION.captures(path).and_then(|found| found.get(1)).map_or("", |extension| extension.as_str())
}

fn scrub_word(word: &str) -> String {
    let inner = word.trim_matches(|c: char| c.is_whitespace() || "'`()[]{}<>,.:!?".contains(c));
    let mark = if inner.contains("://") {
        link(inner)
    } else if inner.contains(";-;") || inner.contains(";+;") || inner.contains('@') {
        tag(inner)
    } else {
        return word.to_owned();
    };
    word.replacen(inner, &mark, 1)
}

/// Leaves the tags that are there already as they are: some of them look like a phone number.
fn scrub_phones(text: &str) -> String {
    static TAG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"#[0-9a-f]{8}\b").expect("a pattern"));
    let mut out = String::with_capacity(text.len());
    let mut from = 0;
    for tag in TAG.find_iter(text) {
        out.push_str(&scrub_untagged(&text[from..tag.start()]));
        out.push_str(tag.as_str());
        from = tag.end();
    }
    out + &scrub_untagged(&text[from..])
}

fn scrub_untagged(text: &str) -> String {
    let part_of_phone = |c: char| c.is_ascii_digit() || "+() .-".contains(c);
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(|c: char| c.is_ascii_digit() || c == '+') {
        let end = rest[start..].find(|c| !part_of_phone(c)).map_or(rest.len(), |len| start + len);
        let run = rest[start..end].trim_end_matches(|c: char| !c.is_ascii_digit());
        let end = start + run.len().max(1);
        let phone = run.bytes().filter(u8::is_ascii_digit).count() >= PHONE_DIGITS && run.parse::<IpAddr>().is_err();
        out.push_str(&rest[..start]);
        if phone {
            out.push_str(&tag(run));
        } else {
            out.push_str(&rest[start..end]);
        }
        rest = &rest[end..];
    }
    out + rest
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_tag_tells_chats_apart_and_names_none() {
        let (one, other) = ("iMessage;-;+15555550100", "iMessage;-;+15555550101");
        assert_eq!(tag(one), tag(one));
        assert_ne!(tag(one), tag(other));
        assert_eq!(tag(one).len(), 9);
    }

    #[test]
    fn a_tag_is_not_tagged_again() {
        let addresses = (0..2000).map(|n| format!("iMessage;-;+1555{n:07}"));
        for address in addresses {
            assert_eq!(scrub(format!("no chat {address} here")), format!("no chat {} here", tag(&address)));
        }
        assert_eq!(scrub_phones("#a1234567, #12345678 and #1234567f"), "#a1234567, #12345678 and #1234567f");
    }

    #[test]
    fn a_link_is_its_host() {
        assert_eq!(link("https://user:word@example.com:8443/invite/abc?token=secret#top"), "example.com");
        assert_eq!(link("mailto:someone@example.com"), "mailto link");
        assert_eq!(link("not a link"), "link");
    }

    #[test]
    fn an_error_keeps_its_words_and_loses_who_it_is_about() {
        for (error, wanted) in [
            ("Chat iMessage;-;+15555550100 does not exist", "Chat {} does not exist"),
            ("no handle for (someone@example.com)", "no handle for ({})"),
            ("cannot reach +1 (555) 555-0100, try later", "cannot reach {}, try later"),
        ] {
            let said = scrub(error);
            let (before, after) = wanted.split_once("{}").unwrap();
            let mark =
                said.strip_prefix(before).and_then(|said| said.strip_suffix(after)).unwrap_or_else(|| panic!("{said}"));
            assert!(mark.len() == 9 && mark.starts_with('#'), "{said}");
        }
        assert_eq!(scrub("opening https://example.com/a?b=c failed"), "opening example.com failed");
        for (said, column) in [(r#""see you at eight""#, 18), (r#""she said \"see you\" and left""#, 31)] {
            let unread = serde_json::from_str::<u32>(said).unwrap_err();
            assert_eq!(scrub(unread), format!("invalid type: string \"..\", expected u32 at line 1 column {column}"));
        }
        assert_eq!(scrub("cut short: \"see you at"), "cut short: \"..");
    }

    #[test]
    fn a_path_leaves_only_its_extension() {
        for (error, wanted) in [
            ("/home/ana/Music/our song.caf: no decoder", "[path].caf: no decoder"),
            ("/home/ana/Take 2: final.caf: no decoder", "[path].caf: no decoder"),
            ("/home/ana/Take 2: final.caf", "[path].caf"),
            ("could not open '/tmp/a b/c.mp4'", "could not open '[path].mp4"),
            ("copy (~/our song.m4a): denied", "copy ([path].m4a: denied"),
            (r"C:\Users\Ana\our song.caf: denied", "[path].caf: denied"),
            (r"\\nas\Ana\our song.caf: denied", "[path].caf: denied"),
            ("path=/home/ana/notes", "path=[path]"),
            ("path:/home/ana/notes", "path:[path]"),
            ("file:///home/ana/our song.caf: gone", "[path].caf: gone"),
            ("/home/ana/a.jpg: /home/ana/b.png: denied", "[path].png: denied"),
        ] {
            assert_eq!(scrub(error), wanted);
        }
        assert!(!scrub("cannot read /home/ana/a \"song\" of ours.caf").contains("ana"));
    }

    /// A log line formats an error through `scrub` or not at all.
    #[test]
    fn no_log_line_has_an_error_as_it_came() {
        fn sources(dir: &std::path::Path, found: &mut Vec<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    sources(&path, found);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    found.push(path);
                }
            }
        }
        let crates = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let mut files = Vec::new();
        for name in ["core", "desktop", "mcp"] {
            sources(&crates.join(name).join("src"), &mut files);
        }
        let log = regex::Regex::new(r"(?s)tracing::(?:error|warn|info|debug|trace)!\((.*?)\);?\n").unwrap();
        let raw = regex::Regex::new(r"\{(?:error|err|e|why|reason)\b|[%?](?:error|err|e)\b").unwrap();
        let bare = regex::Regex::new(r",\s*&?(?:error|err|e|why|reason)\s*[,)]?\s*$").unwrap();
        let mut lines = 0;
        for file in files {
            for line in log.captures_iter(&std::fs::read_to_string(&file).unwrap()) {
                lines += 1;
                let said = line[1].replace("format_args!(\"{error:?}\")", "");
                assert!(!raw.is_match(&said) && !bare.is_match(&said), "{}: {}", file.display(), &line[0]);
            }
        }
        assert!(lines > 30, "the log lines were found");
    }

    #[test]
    fn what_names_nobody_stays() {
        for error in [
            "Request failed (status 502)",
            "tcp connect error: 192.168.100.200:12345 refused",
            "took 1200 ms, + 3 more",
            "agent: findmy/stream returned 502",
            "no such file: chat.db",
            "image/heic and/or audio/x-caf (os error 2)",
        ] {
            assert_eq!(scrub(error), error);
        }
    }
}
