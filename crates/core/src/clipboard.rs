//! Files and images through the clipboard. Plain text goes through GPUI's
//! own clipboard in the desktop crate.
//! Linux: wl-copy / wl-paste on Wayland, xclip on X11. macOS: osascript.
//! Windows: PowerShell.

use std::io;
use std::path::{Path, PathBuf};
#[cfg(not(windows))]
use std::process::Stdio;

#[cfg(test)]
use percent_encoding::utf8_percent_encode;
#[cfg(any(test, all(unix, not(target_os = "macos"))))]
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC};
#[cfg(not(windows))]
use tokio::process::Command;

/// `text/uri-list` to existing local paths; comments and non-file URIs dropped.
pub fn parse_uri_list(text: &str) -> Vec<PathBuf> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .filter(|line| line.starts_with("file://"))
        .filter_map(|line| {
            percent_encoding::percent_decode_str(&line["file://".len()..])
                .decode_utf8()
                .ok()
                .map(|s| PathBuf::from(s.into_owned()))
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
async fn linux_clipboard_attachments(dir: &Path) -> io::Result<Vec<PathBuf>> {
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
            return Ok(paths);
        }
    }

    let Some(image_type) = types.into_iter().find(|t| t.starts_with("image/")) else { return Ok(vec![]) };
    let bytes = if wayland {
        command_output("wl-paste", &["--type", &image_type]).await
    } else {
        command_output("xclip", &["-selection", "clipboard", "-t", &image_type, "-o"]).await
    };
    Ok(vec![save_clipboard_image(dir, &image_type, &bytes).await?])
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

/// Local paths of what the clipboard holds: its files, or its image, saved in `dir`. Empty when
/// it holds neither, and an error when it holds an image that could not be saved.
pub async fn clipboard_attachments(dir: PathBuf) -> io::Result<Vec<PathBuf>> {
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

/// Electron's native paste event expects image/png. Keep the original file for motion,
/// unknown formats and anything too large for the clipboard. Never cache pixels by filename.
#[cfg(all(unix, not(target_os = "macos")))]
async fn clipboard_png(source: &Path) -> Option<Vec<u8>> {
    use crate::image::{Picture, fits_clipboard, picture_decoder};
    use image::{ExtendedColorType, ImageEncoder, codecs::png::PngEncoder};

    let decoder = picture_decoder()?;
    let (width, height, rgba) = decoder(source.to_owned(), Picture::Clipboard).await?;
    if !fits_clipboard(width, height) || rgba.len() != (width * height * 4) as usize {
        return None;
    }
    tokio::task::spawn_blocking(move || {
        let mut bytes = Vec::new();
        PngEncoder::new(&mut bytes).write_image(&rgba, width, height, ExtendedColorType::Rgba8).ok()?;
        Some(bytes)
    })
    .await
    .ok()?
}

/// Preserve path separators, but escape query and fragment markers in a filename.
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
    .remove(b':')
    .remove(b'@')
    .remove(b'&')
    .remove(b'=')
    .remove(b'+')
    .remove(b'$')
    .remove(b',');

#[cfg(all(unix, not(target_os = "macos")))]
async fn linux_copy_file(source: &Path, mime: &str) -> io::Result<()> {
    let program = if std::env::var_os("WAYLAND_DISPLAY").is_some() { "wl-copy" } else { "xclip" };
    copy_file_with(program, source, mime).await
}

/// A server may leave out the type or convert HEIC to JPEG without changing the label.
/// Check only the signature here. The isolated decoder decides what the picture actually is.
#[cfg(all(unix, not(target_os = "macos")))]
async fn may_be_still(source: &Path, mime: &str) -> io::Result<bool> {
    use tokio::io::AsyncReadExt;

    let image = mime.starts_with("image/");
    if mime.ends_with("-sequence") || (!image && !matches!(mime, "" | "application/octet-stream")) {
        return Ok(false);
    }
    let mut header = Vec::with_capacity(32);
    tokio::fs::File::open(source).await?.take(32).read_to_end(&mut header).await?;
    if header.get(4..8) == Some(b"ftyp")
        && matches!(header.get(8..12), Some(b"msf1" | b"hevc" | b"hevx" | b"hevm" | b"hevs" | b"avis"))
    {
        return Ok(false);
    }
    Ok(image || crate::image::is_heif(&header) || image::guess_format(&header).is_ok())
}

#[cfg(all(unix, not(target_os = "macos")))]
async fn linux_payload(source: &Path, mime: &str) -> io::Result<(&'static str, Vec<u8>)> {
    use std::os::unix::ffi::OsStrExt;

    let metadata = tokio::fs::metadata(source).await?;
    if !metadata.is_file() {
        return Err(io::Error::other("The attachment is not a file"));
    }
    let mime = mime.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
    let png = if metadata.len() <= 64 << 20 && may_be_still(source, &mime).await? {
        clipboard_png(source).await
    } else {
        None
    };
    Ok(if let Some(bytes) = png {
        ("image/png", bytes)
    } else {
        let path = std::path::absolute(source)?;
        let address = percent_encoding::percent_encode(path.as_os_str().as_bytes(), ENCODE_URI_SAFE);
        ("text/uri-list", format!("file://{address}\r\n").into_bytes())
    })
}

/// Hands the picture, or the address of any other file, to `program`: `wl-copy`, or else `xclip`.
#[cfg(all(unix, not(target_os = "macos")))]
async fn copy_file_with(program: &str, source: &Path, mime: &str) -> io::Result<()> {
    use tokio::io::AsyncWriteExt;

    let (kind, bytes) = linux_payload(source, mime).await?;
    let mut command = Command::new(program);
    if program.ends_with("wl-copy") {
        command.args(["--type", kind]);
    } else {
        command.args(["-selection", "clipboard", "-t", kind]);
    }
    let started = command.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn();
    let mut child = started.map_err(|error| io::Error::new(error.kind(), format!("{program}: {error}")))?;
    let written = child.stdin.take().expect("piped clipboard input").write_all(&bytes).await;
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

    #[cfg(all(unix, not(target_os = "macos")))]
    #[tokio::test]
    async fn copy_pastes_a_still_as_png_without_changing_the_attachment_or_reusing_a_name() {
        crate::image::tests::decode_pictures();
        let dir = crate::testing::temp_dir("clip");
        for (index, format) in ["jpeg", "webp", "png", "gif"].into_iter().enumerate() {
            let folder = dir.join(format);
            std::fs::create_dir_all(&folder).unwrap();
            let source = folder.join("photo");
            let width = 4 + index as u32;
            let image = image::RgbImage::from_pixel(width, 3, image::Rgb([200, 10, 10]));
            image.save_with_format(&source, image::ImageFormat::from_extension(format).unwrap()).unwrap();
            let original = std::fs::read(&source).unwrap();
            let (kind, bytes) = linux_payload(&source, &format!("image/{format}")).await.unwrap();
            assert_eq!(kind, "image/png");
            let copy = image::load_from_memory_with_format(&bytes, image::ImageFormat::Png).unwrap();
            assert_eq!((copy.width(), copy.height()), (width, 3));
            assert_eq!(std::fs::read(&source).unwrap(), original);
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[tokio::test]
    async fn copy_falls_back_to_the_original_file_and_limits_pixels_and_input_size() {
        use crate::image::fits_clipboard;
        crate::image::tests::decode_pictures();
        let dir = crate::testing::temp_dir("clip");
        let file = dir.join("a #?.png");
        std::fs::write(&file, b"broken").unwrap();
        for mime in ["image/png", "application/pdf", "image/heic-sequence"] {
            let (kind, bytes) = linux_payload(&file, mime).await.unwrap();
            assert_eq!(kind, "text/uri-list");
            let uri = String::from_utf8(bytes).unwrap();
            assert!(uri.contains("a%20%23%3F.png"));
            assert_eq!(parse_uri_list(&uri), std::slice::from_ref(&file));
        }
        let source = image::RgbaImage::from_pixel(1, 1, image::Rgba([1, 2, 3, 80]));
        source.save(&file).unwrap();
        let (_, png) = linux_payload(&file, "image/png").await.unwrap();
        assert_eq!(image::load_from_memory(&png).unwrap().to_rgba8(), source);
        for mime in ["", "application/octet-stream", "IMAGE/HEIC; charset=binary"] {
            assert_eq!(linux_payload(&file, mime).await.unwrap().0, "image/png");
        }
        assert_eq!(linux_payload(&file, "IMAGE/HEIF-SEQUENCE; param=x").await.unwrap().0, "text/uri-list");
        std::fs::write(&file, b"0000ftypmsf1").unwrap();
        assert!(!may_be_still(&file, "image/heic").await.unwrap());
        source.save(&file).unwrap();
        std::fs::OpenOptions::new().write(true).open(&file).unwrap().set_len((64 << 20) + 1).unwrap();
        assert_eq!(linux_payload(&file, "image/png").await.unwrap().0, "text/uri-list");
        assert!(fits_clipboard(4096, 4096));
        for (width, height) in [(4097, 4096), (0, 5), (1, 8193), (u32::MAX, u32::MAX)] {
            assert!(!fits_clipboard(width, height));
        }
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
        assert!(copy_file_with("true", &dir.join("gone.png"), "image/png").await.is_err());
        std::fs::remove_dir_all(&dir).ok();
    }
}
