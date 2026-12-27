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

#[cfg(target_os = "linux")]
#[tokio::test]
async fn copy_keeps_an_animation_even_when_the_helper_only_returns_its_first_frame() {
    use messages::ui::decoded;
    use messages_core::image::Picture;
    use nd::components::media::{DecodeRequest, ImageFit, ImagePipeline, ImageSource};

    nd_helper::set_program(env!("CARGO_BIN_EXE_messages"));
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("animation-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    // Two single-pixel updates on a 3000 by 3000 canvas. One rendered frame fits
    // the 48 MiB animation budget. Two do not.
    let header = b"GIF89a\xb8\x0b\xb8\x0b\x80\0\0\xff\0\0\0\0\xff";
    let frame = b"\x21\xf9\x04\0\x0a\0\0\0\x2c\0\0\0\0\x01\0\x01\0\0\x02\x02";
    let red = [frame.as_slice(), b"\x44\x01\0"].concat();
    let blue = [frame.as_slice(), b"\x4c\x01\0"].concat();
    let path = dir.join("motion.gif");
    std::fs::write(&path, [header.as_slice(), &red, &blue, b";"].concat()).unwrap();
    let request = DecodeRequest::at(ImageSource::file(&path), 4096., 4096., 1., ImageFit::Contain);
    let (done, reply) = tokio::sync::oneshot::channel();
    ImagePipeline::global().load(request, move |result| drop(done.send(result)));
    let picture = reply.await.unwrap().unwrap();
    assert_eq!((picture.width, picture.height), (3000, 3000));
    assert_eq!(picture.frames.len(), 1);
    assert!(picture.frames[0].delay.is_zero());
    assert!(decoded(path, Picture::Clipboard).await.is_none(), "copy would flatten the animation");

    let still = dir.join("still.gif");
    std::fs::write(&still, [header.as_slice(), &red, b";"].concat()).unwrap();
    let (width, height, _) = decoded(still, Picture::Clipboard).await.unwrap();
    assert_eq!((width, height), (3000, 3000));
    std::fs::remove_dir_all(&dir).unwrap();
}
