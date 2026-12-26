//! Files and images through the clipboard. Plain text goes through GPUI's
//! own clipboard in the desktop crate.
//! Linux: wl-copy / wl-paste on Wayland, xclip on X11. macOS: osascript.
//! Windows: PowerShell.

use std::io;
use std::path::{Path, PathBuf};
#[cfg(not(windows))]
use std::process::Stdio;

#[cfg(any(test, all(unix, not(target_os = "macos"))))]
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use tokio::io::AsyncWriteExt;
#[cfg(not(windows))]
use tokio::process::Command;

use crate::config::attachments_dir;
use crate::image::{picture_decoder, picture_to_png};

/// `text/uri-list` to existing local paths; comments, non-file URIs and files of another host dropped.
pub fn parse_uri_list(text: &str) -> Vec<PathBuf> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter_map(|line| line.strip_prefix("file://"))
        .map(|rest| rest.strip_prefix("localhost").unwrap_or(rest))
        .filter(|path| path.starts_with('/'))
        .filter_map(|path| {
            percent_encoding::percent_decode_str(path).decode_utf8().ok().map(|s| PathBuf::from(s.into_owned()))
        })
        .filter(|path| path.exists())
        .collect()
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[cfg(all(unix, not(target_os = "macos")))]
async fn command_output(cmd: &str, args: &[&str]) -> Vec<u8> {
    match Command::new(cmd).args(args).stdout(Stdio::piped()).stderr(Stdio::null()).output().await {
        Ok(out) => out.stdout,
        Err(_) => Vec::new(),
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
async fn command_lines(cmd: &str, args: &[&str]) -> Vec<String> {
    let bytes = command_output(cmd, args).await;
    String::from_utf8_lossy(&bytes).lines().map(|line| line.trim().to_owned()).collect()
}

/// A file made here, removed again unless it is kept.
#[derive(Debug)]
pub struct Written(PathBuf);

impl Written {
    /// Makes `{stem}{end}` in `dir`, or the first free name with a number between the two. A file
    /// that could not be made has its owner all the same: a script may still get to write it.
    async fn reserve(dir: &Path, stem: &str, end: &str) -> (Self, io::Result<tokio::fs::File>) {
        let mut target = dir.join(format!("{stem}{end}"));
        if let Err(error) = tokio::fs::create_dir_all(dir).await {
            return (Self(target), Err(error));
        }
        let mut taken = 0;
        loop {
            match tokio::fs::File::create_new(&target).await {
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    taken += 1;
                    target = dir.join(format!("{stem}-{taken}{end}"));
                }
                made => return (Self(target), made),
            }
        }
    }

    pub async fn save(dir: &Path, stem: &str, end: &str, bytes: &[u8]) -> io::Result<Self> {
        let (written, made) = Self::reserve(dir, stem, end).await;
        let mut file = made?;
        file.write_all(bytes).await?;
        file.flush().await?;
        Ok(written)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn keep(mut self) -> PathBuf {
        std::mem::take(&mut self.0)
    }
}

impl Drop for Written {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = std::fs::remove_file(&self.0);
        }
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
async fn save_clipboard_image(dir: &Path, mime: &str, bytes: &[u8]) -> io::Result<Written> {
    if bytes.is_empty() {
        return Err(io::Error::other("the clipboard gave nothing"));
    }
    let ext = match mime.split('/').nth(1) {
        Some("jpeg") => "jpg".to_owned(),
        Some(other) => other.to_owned(),
        None => "png".to_owned(),
    };
    Written::save(dir, &format!("paste-{}", now_ms()), &format!(".{ext}"), bytes).await
}

#[cfg(all(unix, not(target_os = "macos")))]
async fn linux_clipboard_attachments(dir: &Path) -> io::Result<Pasted> {
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    let types = if wayland {
        command_lines("wl-paste", &["--list-types"]).await
    } else {
        command_lines("xclip", &["-selection", "clipboard", "-t", "TARGETS", "-o"]).await
    };

    if types.iter().any(|t| t == "text/uri-list") {
        let bytes = if wayland {
            command_output("wl-paste", &["--type", "text/uri-list"]).await
        } else {
            command_output("xclip", &["-selection", "clipboard", "-t", "text/uri-list", "-o"]).await
        };
        let paths = parse_uri_list(&String::from_utf8_lossy(&bytes));
        if !paths.is_empty() {
            return Ok(Pasted { files: paths, written: None });
        }
    }

    let Some(image_type) = types.into_iter().find(|t| t.starts_with("image/")) else { return Ok(Pasted::default()) };
    let bytes = if wayland {
        command_output("wl-paste", &["--type", &image_type]).await
    } else {
        command_output("xclip", &["-selection", "clipboard", "-t", &image_type, "-o"]).await
    };
    let written = save_clipboard_image(dir, &image_type, &bytes).await?;
    Ok(Pasted { files: vec![written.path().to_owned()], written: Some(written) })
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
async fn mac_clipboard_attachments(dir: &Path) -> io::Result<Pasted> {
    if let Some(file_path) = run_osascript("POSIX path of (the clipboard as \u{ab}class furl\u{bb})").await {
        if !file_path.is_empty() {
            return Ok(Pasted { files: vec![PathBuf::from(file_path)], written: None });
        }
    }

    let (written, made) = Written::reserve(dir, &format!("paste-{}", now_ms()), ".png").await;
    let script = format!(
        "try\nset d to the clipboard as \u{ab}class PNGf\u{bb}\non error\nreturn \"\"\nend try\n\
         try\nset f to open for access POSIX file \"{0}\" with write permission\nwrite d to f\nclose access f\nreturn \"{0}\"\n\
         on error reason\nreturn \"{UNSAVED}\" & reason\nend try",
        written.path().display()
    );
    let files = pasted(&run_osascript(&script).await.unwrap_or_default(), made.map(drop))?;
    Ok(Pasted { written: Some(written).filter(|written| files == [written.path()]), files })
}

#[cfg(windows)]
async fn windows_clipboard_attachments(dir: &Path) -> io::Result<Pasted> {
    let (written, made) = Written::reserve(dir, &format!("paste-{}", now_ms()), ".png").await;
    // Windows lets nothing else write it while it is open here.
    let made = made.map(drop);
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
        [("MESSAGES_TARGET", written.path().to_string_lossy().into_owned())].into_iter().collect();
    let files = pasted(&crate::windows::powershell(&script, &env).await.unwrap_or_default(), made)?;
    Ok(Pasted { written: Some(written).filter(|written| files == [written.path()]), files })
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

#[derive(Debug, Default)]
pub struct Pasted {
    pub files: Vec<PathBuf>,
    /// It was an image, and this is the one file, written here. Files that were copied are not.
    pub written: Option<Written>,
}

/// Local paths of what the clipboard holds: its files, or its image, saved in `dir`. Empty when
/// it holds neither, and an error when it holds an image that could not be saved.
pub async fn clipboard_attachments(dir: PathBuf) -> io::Result<Pasted> {
    #[cfg(windows)]
    {
        windows_clipboard_attachments(&dir).await
    }
    #[cfg(target_os = "macos")]
    {
        mac_clipboard_attachments(&dir).await
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        linux_clipboard_attachments(&dir).await
    }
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

    #[test]
    fn decodes_file_uri_entries_that_exist() {
        let full_path = existing_file();
        let uri = format!("file://{}", utf8_percent_encode(&full_path.to_string_lossy(), ENCODE_URI_SAFE));
        let text = format!("{uri}\n");
        assert_eq!(parse_uri_list(&text), vec![full_path]);
    }

    #[test]
    fn drops_entries_that_are_not_file_uris() {
        assert!(parse_uri_list("https://example.com/a.jpg\n").is_empty());
    }

    #[test]
    fn drops_files_of_another_host() {
        // Read as a path from the working directory, `src/lib.rs` is there.
        assert!(parse_uri_list("file://src/lib.rs\nfile://\nfile://localhost\n").is_empty());
        let here = existing_file();
        let path = utf8_percent_encode(&here.to_string_lossy(), ENCODE_URI_SAFE).to_string();
        assert!(parse_uri_list(&format!("file://elsewhere{path}\nfile://localhostile{path}\n")).is_empty());
        assert_eq!(parse_uri_list(&format!("file://localhost{path}\n")), vec![here]);
    }

    #[test]
    fn drops_comments_and_blank_lines() {
        let existing = existing_file();
        let uri = format!("file://{}", utf8_percent_encode(&existing.to_string_lossy(), ENCODE_URI_SAFE));
        let text = format!("# a comment\n\n{uri}\n");
        assert_eq!(parse_uri_list(&text), vec![existing]);
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[tokio::test]
    async fn an_image_that_cannot_be_saved_is_an_error() {
        let dir = crate::testing::temp_dir("paste");
        let saved = save_clipboard_image(&dir.join("new"), "image/jpeg", b"pixels").await.unwrap().keep();
        assert_eq!(
            (saved.extension().unwrap().to_str(), std::fs::read(&saved).unwrap()),
            (Some("jpg"), b"pixels".to_vec())
        );
        assert!(save_clipboard_image(&saved, "image/png", b"pixels").await.is_err());
        assert!(save_clipboard_image(&dir, "image/png", b"").await.is_err());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[tokio::test]
    async fn what_was_written_goes_unless_it_is_kept_and_takes_no_name_that_is_taken() {
        let dir = crate::testing::temp_dir("written");
        std::fs::write(dir.join("a.png"), "theirs").unwrap();
        let written = Written::save(&dir, "a", ".png", b"ours").await.unwrap();
        assert_eq!(written.path(), dir.join("a-1.png"));
        drop(written);
        assert!(!dir.join("a-1.png").exists());
        let kept = Written::save(&dir, "a", ".png", b"ours").await.unwrap().keep();
        assert_eq!(std::fs::read(kept).unwrap(), b"ours");
        assert_eq!(std::fs::read(dir.join("a.png")).unwrap(), b"theirs");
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

    #[test]
    fn drops_file_uri_entries_whose_path_does_not_exist() {
        assert!(parse_uri_list("file:///no/such/file-xyz.jpg\n").is_empty());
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
