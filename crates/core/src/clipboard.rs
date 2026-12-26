//! Files and images through the clipboard. Plain text goes through GPUI's
//! own clipboard in the desktop crate.
//! Linux: wl-copy / wl-paste on Wayland, xclip on X11. macOS: osascript.
//! Windows: PowerShell.

#[cfg(all(unix, not(target_os = "macos")))]
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
#[cfg(not(windows))]
use std::process::Stdio;
#[cfg(all(unix, not(target_os = "macos")))]
use std::time::Duration;

#[cfg(any(test, all(unix, not(target_os = "macos"))))]
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
#[cfg(not(windows))]
use tokio::process::Command;

use crate::config::attachments_dir;
use crate::image::{picture_decoder, picture_to_png};

/// How long the clipboard's owner gets, all of what is asked of it together.
#[cfg(all(unix, not(target_os = "macos")))]
const ANSWER_LIMIT: Duration = Duration::from_secs(3);
/// More than a list of files is ever long, and more than a picture is ever big.
#[cfg(all(unix, not(target_os = "macos")))]
const LIST_LIMIT: u64 = 4 << 20;
#[cfg(all(unix, not(target_os = "macos")))]
const IMAGE_LIMIT: u64 = 256 << 20;

/// The files on the clipboard.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CopiedFiles {
    /// Those that are there, each once.
    pub files: Vec<PathBuf>,
    pub missing: usize,
    /// On another computer.
    pub elsewhere: usize,
}

impl CopiedFiles {
    /// Whether the clipboard named no file at all.
    pub fn is_empty(&self) -> bool {
        self.files.is_empty() && self.missing == 0 && self.elsewhere == 0
    }

    fn found(named: Vec<PathBuf>, elsewhere: usize) -> Self {
        let all = named.len();
        let files: Vec<PathBuf> = named.into_iter().filter(|path| path.exists()).collect();
        Self { missing: all - files.len(), files, elsewhere }
    }
}

/// The paths a list of files names, each once, and how many of its entries are on another computer.
/// `text/uri-list`, or what GNOME's file manager writes: that with `copy` or `cut` in front.
#[cfg(any(test, all(unix, not(target_os = "macos"))))]
fn parse_file_list(text: &str, host: &str) -> (Vec<PathBuf>, usize) {
    let (mut named, mut elsewhere) = (Vec::new(), 0);
    let mut seen = std::collections::HashSet::new();
    for address in text.lines().filter_map(|line| line.trim().strip_prefix("file://")) {
        match local_path(address, host) {
            Some(path) if seen.insert(path.clone()) => named.push(path),
            Some(_) => {}
            None => elsewhere += 1,
        }
    }
    (named, elsewhere)
}

/// The path in what follows `file://`, None when it is on a computer other than `host`, this one.
#[cfg(any(test, all(unix, not(target_os = "macos"))))]
fn local_path(address: &str, host: &str) -> Option<PathBuf> {
    let (authority, path) = address.split_at(address.find('/')?);
    let here = ["", "localhost", host].iter().any(|name| authority.eq_ignore_ascii_case(name));
    let bytes: Vec<u8> = percent_encoding::percent_decode_str(path).collect();
    #[cfg(unix)]
    let path: std::ffi::OsString = std::os::unix::ffi::OsStringExt::from_vec(bytes);
    #[cfg(not(unix))]
    let path = std::ffi::OsString::from(String::from_utf8(bytes).ok()?);
    here.then(|| path.into())
}

/// Whether `text`, a path or a `file://` address in each line, names the same files as `list`.
#[cfg(any(test, all(unix, not(target_os = "macos"))))]
fn names_the_same(text: &str, list: &str, host: &str) -> bool {
    // A file manager writes the bytes of a name that are no text as something else.
    let key = |path: PathBuf| path.components().collect::<PathBuf>().to_string_lossy().into_owned();
    let lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let named: std::collections::HashSet<String> = lines
        .filter_map(|line| match line.strip_prefix("file://") {
            Some(address) => local_path(address, host),
            None => Some(line.into()),
        })
        .map(key)
        .collect();
    named == parse_file_list(list, host).0.into_iter().map(key).collect()
}

#[cfg(all(unix, not(target_os = "macos")))]
fn this_host() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname").map(|name| name.trim().to_owned()).unwrap_or_default()
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// What `program` prints, None when it says that the clipboard has no such thing.
#[cfg(all(unix, not(target_os = "macos")))]
async fn ask(program: &str, args: &[&str], limit: u64) -> io::Result<Option<Vec<u8>>> {
    use tokio::io::AsyncReadExt;
    let mut command = Command::new(program);
    command.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true);
    let mut child = command.spawn().map_err(|error| match error.kind() {
        io::ErrorKind::NotFound => io::Error::new(error.kind(), format!("{program} is not installed")),
        kind => io::Error::new(kind, format!("{program}: {error}")),
    })?;
    let mut bytes = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        stdout.take(limit + 1).read_to_end(&mut bytes).await?;
    }
    if bytes.len() as u64 > limit {
        return Err(io::Error::other("there is too much on the clipboard"));
    }
    Ok(child.wait().await?.success().then_some(bytes))
}

/// `answer`, unless the clipboard's owner takes too long for it.
#[cfg(all(unix, not(target_os = "macos")))]
async fn in_time<T>(answer: impl Future<Output = io::Result<T>>) -> io::Result<T> {
    let late = |_| Err(io::Error::new(io::ErrorKind::TimedOut, "the clipboard did not answer"));
    tokio::time::timeout(ANSWER_LIMIT, answer).await.unwrap_or_else(late)
}

#[cfg(all(unix, not(target_os = "macos")))]
async fn save_clipboard_image(dir: &Path, mime: &str, bytes: &[u8]) -> io::Result<PathBuf> {
    if bytes.is_empty() {
        return Err(io::Error::other("the clipboard gave nothing"));
    }
    let ext = match mime.split('/').nth(1) {
        Some("jpeg") => "jpg".to_owned(),
        Some(other) => other.to_owned(),
        None => "png".to_owned(),
    };
    tokio::fs::create_dir_all(dir).await?;
    let target = dir.join(format!("paste-{}.{ext}", now_ms()));
    tokio::fs::write(&target, bytes).await?;
    Ok(target)
}

#[cfg(all(unix, not(target_os = "macos")))]
async fn linux_types(wayland: bool) -> io::Result<Vec<String>> {
    let printed = if wayland {
        ask("wl-paste", &["--list-types"], LIST_LIMIT).await?
    } else {
        ask("xclip", &["-selection", "clipboard", "-t", "TARGETS", "-o"], LIST_LIMIT).await?
    };
    let printed = printed.unwrap_or_default();
    Ok(String::from_utf8_lossy(&printed).lines().map(|line| line.trim().to_owned()).collect())
}

#[cfg(all(unix, not(target_os = "macos")))]
async fn linux_read(wayland: bool, mime: &str, limit: u64) -> io::Result<Option<Vec<u8>>> {
    if wayland {
        ask("wl-paste", &["--type", mime], limit).await
    } else {
        ask("xclip", &["-selection", "clipboard", "-t", mime, "-o"], limit).await
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
const FILE_LISTS: [&str; 2] = ["text/uri-list", "x-special/gnome-copied-files"];

/// The list of files on the clipboard, as its owner wrote it. Whatever is in the list was read at
/// once: another process could be told of another copy.
#[cfg(all(unix, not(target_os = "macos")))]
async fn linux_file_list() -> io::Result<String> {
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    for mime in FILE_LISTS {
        let list = linux_read(wayland, mime, LIST_LIMIT).await?.unwrap_or_default();
        let list = String::from_utf8_lossy(&list).into_owned();
        if list.lines().any(|line| line.trim().starts_with("file://")) {
            return Ok(list);
        }
    }
    Ok(String::new())
}

#[cfg(all(unix, not(target_os = "macos")))]
async fn linux_image(dir: &Path) -> io::Result<Option<PathBuf>> {
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    let types = linux_types(wayland).await?;
    let Some(image_type) = types.into_iter().find(|t| t.starts_with("image/")) else { return Ok(None) };
    let bytes = linux_read(wayland, &image_type, IMAGE_LIMIT).await?.unwrap_or_default();
    save_clipboard_image(dir, &image_type, &bytes).await.map(Some).map_err(unsaved)
}

#[cfg(target_os = "macos")]
async fn run_osascript(script: &str) -> Option<String> {
    let output = Command::new("osascript")
        .arg("-e")
        .arg(script)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .await
        .ok()?;
    if output.status.success() { Some(String::from_utf8_lossy(&output.stdout).trim().to_owned()) } else { None }
}

#[cfg(target_os = "macos")]
async fn mac_clipboard_attachments(dir: &Path) -> io::Result<Vec<PathBuf>> {
    if let Some(file_path) = run_osascript("POSIX path of (the clipboard as \u{ab}class furl\u{bb})").await {
        if !file_path.is_empty() {
            return Ok(vec![PathBuf::from(file_path)]);
        }
    }

    let made = tokio::fs::create_dir_all(dir).await;
    let target = dir.join(format!("paste-{}.png", now_ms()));
    let script = format!(
        "try\nset d to the clipboard as \u{ab}class PNGf\u{bb}\non error\nreturn \"\"\nend try\n\
         try\nset f to open for access POSIX file \"{0}\" with write permission\nwrite d to f\nclose access f\nreturn \"{0}\"\n\
         on error reason\nreturn \"{UNSAVED}\" & reason\nend try",
        target.display()
    );
    pasted(&run_osascript(&script).await.unwrap_or_default(), made)
}

#[cfg(windows)]
async fn windows_clipboard_attachments(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let made = tokio::fs::create_dir_all(dir).await;
    let target = dir.join(format!("paste-{}.png", now_ms()));
    let script = format!(
        "Add-Type -AssemblyName System.Windows.Forms, System.Drawing\n\
if ([Windows.Forms.Clipboard]::ContainsFileDropList()) {{ [Windows.Forms.Clipboard]::GetFileDropList() }}\n\
elseif ([Windows.Forms.Clipboard]::ContainsImage()) {{\n\
  try {{\n\
    [Windows.Forms.Clipboard]::GetImage().Save($env:MESSAGES_TARGET, [Drawing.Imaging.ImageFormat]::Png)\n\
    $env:MESSAGES_TARGET\n\
  }} catch {{ '{UNSAVED}' + $_.Exception.GetBaseException().Message }}\n\
}}"
    );
    let env: std::collections::HashMap<&str, String> =
        [("MESSAGES_TARGET", target.to_string_lossy().into_owned())].into_iter().collect();
    pasted(&crate::windows::powershell(&script, &env).await.unwrap_or_default(), made)
}

/// What the scripts print before the reason when there is an image and it could not be written.
#[cfg(any(test, windows, target_os = "macos"))]
const UNSAVED: &str = "unsaved: ";

/// The files a script printed, one per line. A folder that could not be `made` is why an image
/// was not written, and says more than the script does.
#[cfg(any(test, windows, target_os = "macos"))]
fn pasted(printed: &str, made: io::Result<()>) -> io::Result<Vec<PathBuf>> {
    if let Some(reason) = printed.trim().strip_prefix(UNSAVED) {
        made?;
        return Err(io::Error::other(reason.to_owned()));
    }
    Ok(printed
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(PathBuf::from)
        .filter(|path| path.exists())
        .collect())
}

fn unsaved(error: io::Error) -> io::Error {
    io::Error::new(error.kind(), format!("the image could not be saved ({error})"))
}

/// What the clipboard holds: its files, or its image, saved in `dir`. Empty when it holds neither.
#[cfg(any(windows, target_os = "macos"))]
pub async fn clipboard_attachments(dir: PathBuf) -> io::Result<CopiedFiles> {
    #[cfg(windows)]
    let files = windows_clipboard_attachments(&dir).await;
    #[cfg(target_os = "macos")]
    let files = mac_clipboard_attachments(&dir).await;
    Ok(CopiedFiles { files: files.map_err(unsaved)?, ..CopiedFiles::default() })
}

/// The files a file manager copied, or, with somewhere to `keep` it, the image on the clipboard.
/// None when the files are not those that `text` names, which was on the clipboard before. Empty
/// when there is neither.
#[cfg(all(unix, not(target_os = "macos")))]
pub async fn copied_files(text: Option<String>, keep: Option<PathBuf>) -> io::Result<Option<CopiedFiles>> {
    in_time(async {
        let (list, host) = (linux_file_list().await?, this_host());
        if !list.is_empty() {
            if text.is_some_and(|text| !names_the_same(&text, &list, &host)) {
                return Ok(None);
            }
            let (named, elsewhere) = parse_file_list(&list, &host);
            let found = move || CopiedFiles::found(named, elsewhere);
            return tokio::task::spawn_blocking(found).await.map(Some).map_err(io::Error::other);
        }
        let image = match keep {
            Some(dir) => linux_image(&dir).await?,
            None => None,
        };
        // Text that names files is pasted as text only when the clipboard says it has no files.
        if image.is_none() && text.is_some() {
            let types = linux_types(std::env::var_os("WAYLAND_DISPLAY").is_some()).await?;
            if types.iter().all(|t| t.is_empty()) || types.iter().any(|t| FILE_LISTS.contains(&t.as_str())) {
                return Err(io::Error::other("the clipboard did not give its files"));
            }
        }
        Ok(Some(CopiedFiles { files: image.into_iter().collect(), ..CopiedFiles::default() }))
    })
    .await
}

/// Used where GPUI's clipboard is not reachable (the Windows toast path, tests).
pub async fn copy_text(text: &str) {
    #[cfg(windows)]
    {
        let env: std::collections::HashMap<&str, String> = [("MESSAGES_TEXT", text.to_owned())].into_iter().collect();
        if crate::windows::powershell("Set-Clipboard -Value $env:MESSAGES_TEXT", &env).await.is_none() {
            tracing::error!("clipboard: Set-Clipboard failed");
        }
        return;
    }
    #[cfg(not(windows))]
    {
        let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
        let (cmd, args): (&str, &[&str]) = if cfg!(target_os = "macos") {
            ("pbcopy", &[])
        } else if wayland {
            ("wl-copy", &[])
        } else {
            ("xclip", &["-selection", "clipboard"])
        };
        let mut child = match Command::new(cmd)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => child,
            Err(error) => {
                tracing::error!("clipboard: {}", crate::private::scrub(error));
                return;
            }
        };
        if let Some(mut stdin) = child.stdin.take() {
            use tokio::io::AsyncWriteExt;
            if let Err(error) = stdin.write_all(text.as_bytes()).await {
                tracing::error!("clipboard: {}", crate::private::scrub(error));
            }
            drop(stdin);
        }
        let _ = child.wait().await;
    }
}

/// A JPEG re-encoded once to `clip-<name>.png` beside the cache; PNG passes through; anything else is None.
pub async fn png_for(source: &Path, mime: &str) -> Option<PathBuf> {
    png_for_in(&attachments_dir(), source, mime).await
}

async fn png_for_in(dir: &Path, source: &Path, mime: &str) -> Option<PathBuf> {
    if mime == "image/png" {
        return Some(source.to_path_buf());
    }
    if mime != "image/jpeg" {
        return None;
    }
    let stem = source.file_stem()?.to_string_lossy().into_owned();
    let target = dir.join(format!("clip-{stem}.png"));
    if target.exists() {
        return Some(target);
    }
    picture_to_png(picture_decoder()?, source, &target).await.then_some(target)
}

/// encodeURI's safe set: unreserved plus the small set of reserved characters it leaves alone.
#[cfg(any(test, all(unix, not(target_os = "macos"))))]
const ENCODE_URI_SAFE: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'!')
    .remove(b'~')
    .remove(b'*')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')')
    .remove(b';')
    .remove(b'/')
    .remove(b'?')
    .remove(b':')
    .remove(b'@')
    .remove(b'&')
    .remove(b'=')
    .remove(b'+')
    .remove(b'$')
    .remove(b',')
    .remove(b'#');

#[cfg(all(unix, not(target_os = "macos")))]
async fn linux_copy_file(source: &Path, mime: &str) -> io::Result<()> {
    let program = if std::env::var_os("WAYLAND_DISPLAY").is_some() { "wl-copy" } else { "xclip" };
    copy_file_with(program, source, mime).await
}

/// Hands the picture, or the address of any other file, to `program`: `wl-copy`, or else `xclip`.
#[cfg(all(unix, not(target_os = "macos")))]
async fn copy_file_with(program: &str, source: &Path, mime: &str) -> io::Result<()> {
    use tokio::io::AsyncWriteExt;
    let png = if mime.starts_with("image/") { png_for(source, mime).await } else { None };
    let picture = mime.starts_with("image/").then(|| png.as_deref().unwrap_or(source));
    let kind = match picture {
        Some(_) if png.is_some() => "image/png",
        Some(_) => mime,
        None => "text/uri-list",
    };
    let input = match picture {
        Some(picture) => Stdio::from(std::fs::File::open(picture)?),
        None => Stdio::piped(),
    };
    let mut command = Command::new(program);
    if program.ends_with("wl-copy") {
        command.args(["--type", kind]);
    } else {
        command.args(["-selection", "clipboard", "-t", kind]);
    }
    let started = command.stdin(input).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
    let mut child = started.map_err(|error| io::Error::new(error.kind(), format!("{program}: {error}")))?;
    let written = match child.stdin.take() {
        Some(mut stdin) => {
            let address = utf8_percent_encode(&source.to_string_lossy(), ENCODE_URI_SAFE).to_string();
            stdin.write_all(format!("file://{address}\r\n").as_bytes()).await
        }
        None => Ok(()),
    };
    let status = child.wait().await?;
    if !status.success() {
        return Err(io::Error::other(format!("{program} failed ({status})")));
    }
    written
}

/// An image goes on as the bitmap plus the file, so a browser pastes the picture and Finder pastes the file.
#[cfg(target_os = "macos")]
async fn mac_copy_file(source: &Path, mime: &str) -> io::Result<()> {
    let image_line = if mime.starts_with("image/") {
        format!(
            "const image = $.NSImage.alloc.initWithContentsOfFile({0})\nif (!image.isNil()) items.addObject(image)",
            serde_json::to_string(&source.to_string_lossy()).unwrap_or_default()
        )
    } else {
        String::new()
    };
    let script = format!(
        "ObjC.import('AppKit')\nconst pb = $.NSPasteboard.generalPasteboard\npb.clearContents\nconst items = $.NSMutableArray.alloc.init\n{image_line}\nitems.addObject($.NSURL.fileURLWithPath({0}))\nif (!pb.writeObjects(items)) throw new Error('not written')\n",
        serde_json::to_string(&source.to_string_lossy()).unwrap_or_default()
    );
    let status = Command::new("osascript")
        .arg("-l")
        .arg("JavaScript")
        .arg("-e")
        .arg(&script)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await?;
    if status.success() { Ok(()) } else { Err(io::Error::other(format!("osascript failed ({status})"))) }
}

/// Same pairing as macOS: the bitmap for whatever pastes pictures, the file drop for Explorer.
#[cfg(windows)]
async fn windows_copy_file(source: &Path, mime: &str) -> io::Result<()> {
    let script = "Add-Type -AssemblyName System.Windows.Forms, System.Drawing\n\
$data = New-Object Windows.Forms.DataObject\n\
if ($env:MESSAGES_IMAGE -eq '1') { try { $data.SetImage([Drawing.Image]::FromFile($env:MESSAGES_SOURCE)) } catch {} }\n\
$files = New-Object Collections.Specialized.StringCollection\n\
[void]$files.Add($env:MESSAGES_SOURCE)\n\
$data.SetFileDropList($files)\n\
[Windows.Forms.Clipboard]::SetDataObject($data, $true)";
    let env: std::collections::HashMap<&str, String> = [
        ("MESSAGES_SOURCE", source.to_string_lossy().into_owned()),
        ("MESSAGES_IMAGE", if mime.starts_with("image/") { "1".to_owned() } else { "0".to_owned() }),
    ]
    .into_iter()
    .collect();
    let ran = crate::windows::powershell(script, &env).await;
    ran.map(drop).ok_or_else(|| io::Error::other("PowerShell could not set the clipboard"))
}

/// Puts a file from the attachment cache on the clipboard: an image as an image, anything else as a file.
pub async fn copy_file(source: &Path, mime: &str) -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        mac_copy_file(source, mime).await
    }
    #[cfg(windows)]
    {
        windows_copy_file(source, mime).await
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        linux_copy_file(source, mime).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// This test file itself, guaranteed to exist and stable regardless of the test runner's cwd.
    fn existing_file() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("src/clipboard.rs")
    }

    fn address(path: &Path) -> String {
        format!("file://{}", utf8_percent_encode(&path.to_string_lossy(), ENCODE_URI_SAFE))
    }

    fn found(list: &str) -> CopiedFiles {
        let (named, elsewhere) = parse_file_list(list, "desk");
        CopiedFiles::found(named, elsewhere)
    }

    #[test]
    fn a_copied_file_is_attached_once_whichever_way_it_is_listed() {
        let (file, uri) = (existing_file(), address(&existing_file()));
        for list in [
            format!("{uri}\r\n"),
            format!("# a comment\n\nhttps://example.com/a.jpg\n{uri}\n"),
            format!("copy\n{uri}"),
            format!("cut\n{uri}"),
            format!("{uri}\n{uri}\n{}\n", uri.replace("clipboard", "%63lipboard")),
        ] {
            assert_eq!(found(&list), CopiedFiles { files: vec![file.clone()], ..CopiedFiles::default() }, "{list}");
            assert!(file.exists(), "a cut file stays");
        }
        let gone = found(&format!("file:///no/such/file-xyz.jpg\n{uri}\n"));
        assert_eq!((gone.files, gone.missing, gone.elsewhere), (vec![file], 1, 0));
        assert!(found("https://example.com/a.jpg\n").is_empty());
    }

    #[test]
    fn a_file_on_another_computer_is_not_the_one_here_with_its_name() {
        let path = existing_file().display().to_string();
        for here in ["", "localhost", "LOCALHOST", "desk", "Desk"] {
            assert_eq!(found(&format!("file://{here}{path}\n")).files, [existing_file()], "{here:?}");
        }
        // The tests run in the folder of the crate, where `src/clipboard.rs` is.
        for elsewhere in [format!("nas{path}"), "src/clipboard.rs".into(), "desk2/etc/hosts".into(), "src".into()] {
            let list = found(&format!("file://{elsewhere}\n"));
            assert_eq!((list.files, list.elsewhere), (vec![], 1), "{elsewhere}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_name_that_is_not_utf_8_is_found_and_written_down() {
        use std::os::unix::ffi::OsStrExt;
        let dir = crate::testing::temp_dir("name");
        let file = dir.join(std::ffi::OsStr::from_bytes(b"caf\xe9 100%.txt"));
        std::fs::write(&file, b"text").unwrap();
        let list = format!("file://{}/caf%E9%20100%25.txt\n", dir.display());
        assert_eq!(found(&list).files, std::slice::from_ref(&file));
        assert!(names_the_same(&file.to_string_lossy(), &list, "desk"));

        #[derive(serde::Serialize, serde::Deserialize)]
        struct Kept(#[serde(with = "crate::path_text")] PathBuf);
        for path in [file, "/plain/file.txt".into()] {
            let kept: Kept = serde_json::from_str(&serde_json::to_string(&Kept(path.clone())).unwrap()).unwrap();
            assert_eq!(kept.0, path);
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_text_and_the_list_of_one_copy_name_the_same_files() {
        let list = "copy\nfile:///a/b%20c\nfile://desk/d/";
        for (text, same) in [
            ("/a/b c\n/d", true),
            ("file:///d\r\nfile:///a/b%20c\r\n", true),
            ("/a/b c", false),
            ("/a/b c\n/d\n/e", false),
            ("/d\n/a/other", false),
        ] {
            assert_eq!(names_the_same(text, list, "desk"), same, "{text:?}");
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[tokio::test(start_paused = true)]
    async fn an_owner_that_does_not_answer_is_not_waited_for() {
        let asked = std::time::Instant::now();
        let late = in_time(ask("sleep", &["60"], LIST_LIMIT)).await.unwrap_err();
        assert_eq!((late.kind(), late.to_string().as_str()), (io::ErrorKind::TimedOut, "the clipboard did not answer"));
        assert!(asked.elapsed() < Duration::from_secs(30));
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[tokio::test]
    async fn what_a_helper_says_is_told_from_one_that_cannot() {
        assert_eq!(ask("echo", &["list"], LIST_LIMIT).await.unwrap().unwrap(), b"list\n");
        assert_eq!(ask("false", &[], LIST_LIMIT).await.unwrap(), None);
        assert_eq!(
            ask("no-such-helper", &[], LIST_LIMIT).await.unwrap_err().to_string(),
            "no-such-helper is not installed"
        );
        assert_eq!(ask("yes", &[], 1000).await.unwrap_err().to_string(), "there is too much on the clipboard");
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[tokio::test]
    async fn an_image_that_cannot_be_saved_is_an_error() {
        let dir = crate::testing::temp_dir("paste");
        let saved = save_clipboard_image(&dir.join("new"), "image/jpeg", b"pixels").await.unwrap();
        assert_eq!(
            (saved.extension().unwrap().to_str(), std::fs::read(&saved).unwrap()),
            (Some("jpg"), b"pixels".to_vec())
        );
        assert!(save_clipboard_image(&saved, "image/png", b"pixels").await.is_err());
        assert!(save_clipboard_image(&dir, "image/png", b"").await.is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn reads_what_a_clipboard_script_printed() {
        let file = existing_file();
        assert_eq!(pasted(&format!("{}\r\n/no/such/file\r\n", file.display()), Ok(())).unwrap(), [file]);
        assert!(pasted("", Err(io::Error::other("no folder"))).unwrap().is_empty());
        let unsaved = format!("{UNSAVED}the disk is full\r\n");
        assert_eq!(pasted(&unsaved, Ok(())).unwrap_err().to_string(), "the disk is full");
        assert_eq!(pasted(&unsaved, Err(io::Error::other("no folder"))).unwrap_err().to_string(), "no folder");
    }

    #[tokio::test]
    async fn hands_a_png_straight_back_and_leaves_formats_it_cannot_decode_alone() {
        let dir = crate::testing::temp_dir("clip");
        let png = dir.join("a.png");
        assert_eq!(png_for_in(&dir, &png, "image/png").await, Some(png));
        assert_eq!(png_for_in(&dir, &dir.join("a.heic"), "image/heic").await, None);
        assert_eq!(png_for_in(&dir, &dir.join("a.gif"), "image/gif").await, None);
    }

    #[tokio::test]
    async fn re_encodes_a_jpeg_as_png_once() {
        crate::image::tests::decode_pictures();
        let dir = crate::testing::temp_dir("clip");
        let jpeg = dir.join("photo.jpg");
        image::RgbImage::from_pixel(4, 3, image::Rgb([200, 10, 10])).save(&jpeg).unwrap();
        let png = png_for_in(&dir, &jpeg, "image/jpeg").await.unwrap();
        assert_eq!(png, dir.join("clip-photo.png"));
        assert_eq!(image::image_dimensions(&png).unwrap(), (4, 3));
        assert_eq!(&std::fs::read(&png).unwrap()[..4], b"\x89PNG");
        std::fs::write(&png, b"kept").unwrap();
        assert_eq!(png_for_in(&dir, &jpeg, "image/jpeg").await, Some(png.clone()));
        assert_eq!(std::fs::read(&png).unwrap(), b"kept");
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[tokio::test]
    async fn a_copy_that_did_not_work_says_so() {
        let dir = std::env::temp_dir().join(format!("messages-copy-{}-{}", std::process::id(), fastrand::u64(..)));
        std::fs::create_dir_all(&dir).unwrap();
        let (picture, file) = (dir.join("a.png"), dir.join("a.pdf"));
        std::fs::write(&picture, b"picture").unwrap();
        std::fs::write(&file, b"file").unwrap();
        for (source, mime) in [(&picture, "image/png"), (&file, "application/pdf")] {
            assert!(copy_file_with("false", source, mime).await.is_err(), "{mime}: it failed");
            assert!(copy_file_with("no-such-program", source, mime).await.is_err(), "{mime}: it is not there");
        }
        assert!(copy_file_with("true", &picture, "image/png").await.is_ok());
        assert!(copy_file_with("true", &dir.join("gone.png"), "image/png").await.is_err());
        std::fs::remove_dir_all(&dir).ok();
    }
}
