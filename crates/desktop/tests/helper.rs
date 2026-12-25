//! nd reads files from strangers in a copy of this executable. The copy has to be a helper and
//! nothing else: no settings moved, no instance claimed, no thread of the app's.
#![cfg(unix)]

use std::io::Read;
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use messages_core::config::{Config, ServerConfig};

/// What a helper of nd's says once it is confined and waits for a file.
const READY: u8 = 0xc0;

fn files(dir: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() { found.extend(files(&path)) } else { found.push(path) }
    }
    found
}

#[test]
fn a_helper_start_runs_nothing_of_the_app() {
    let home = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("helper-{}", std::process::id()));
    let old = home.join("config/messages/config.json");
    std::fs::create_dir_all(old.parent().unwrap()).unwrap();
    let config = Config {
        server: Some(ServerConfig { url: "http://mac.example:1234".into(), password: String::new() }),
        ..Config::default()
    };
    assert!(!messages::migrate::import(&config).is_empty(), "there is something to move");
    std::fs::write(&old, serde_json::to_vec(&config).unwrap()).unwrap();

    let (questions, theirs) = UnixStream::pair().unwrap();
    let mut helper = Command::new(env!("CARGO_BIN_EXE_messages"))
        .args(["--nd-helper", "picture", "1073741824"])
        .env_remove("ND_APP_CONFIG_DIR")
        .env_remove("ND_APP_DATA_DIR")
        .env("HOME", &home)
        .env("TMPDIR", &home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_STATE_HOME", home.join("state"))
        .env("XDG_CACHE_HOME", home.join("cache"))
        .env("XDG_RUNTIME_DIR", home.join("run"))
        .stdin(Stdio::from(OwnedFd::from(theirs)))
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut first = [0];
    let read = helper.stdout.take().unwrap().read_exact(&mut first);
    #[cfg(target_os = "linux")]
    let threads = std::fs::read_dir(format!("/proc/{}/task", helper.id())).map(Iterator::count);
    drop(questions);
    let ended = helper.wait().unwrap();

    assert!(read.is_ok() && first == [READY], "it serves: {read:?}, {first:?}, {ended}");
    #[cfg(target_os = "linux")]
    assert_eq!(threads.unwrap(), 1, "no runtime and no other thread");
    assert!(ended.success(), "{ended}");
    assert_eq!(files(&home), [old], "it writes nothing");
    std::fs::remove_dir_all(&home).unwrap();
}
