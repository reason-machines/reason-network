//! Small text files and images carried in a message: read from paths on the sender's computer, checked against the limits on both
//! sides, and saved in the recipient's inbox folder (`<state home>/inbox/<folder>/<name>`, the folder named by a local
//! id, never the sender's), never executable and never opened. They travel inside the message itself, so they are as
//! authenticated as its text.

use crate::{proto::Attachment, render};
use anyhow::{Result, anyhow, bail};
use data_encoding::BASE64;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::Read,
    path::{Component, Path, PathBuf},
    time::{Duration, Instant},
};

pub const MAX_FILE: usize = 256 * 1024;
pub const MAX_TOTAL: usize = 512 * 1024;
pub const MAX_FILES: usize = 10;
/// A name is cut to this many characters and UTF-8 bytes (with any `-2` suffix), keeping its extension: every file
/// system takes it.
const MAX_NAME: usize = 100;
const MAX_NAME_BYTES: usize = 200;
/// What a machine's presence lists when its engine takes files. One that doesn't would drop them.
pub const FEATURE: &str = "files";
/// And when it takes images among them: an older one would save their base64 as text.
pub const IMAGES: &str = "images";
/// An image can be this big, and a message's images this big together: in base64, with its text files, they fit a frame.
pub const MAX_IMAGE: usize = 1024 * 1024;
pub const MAX_IMAGES_TOTAL: usize = 1536 * 1024;
/// And a message's images have at most this many pixels together: a small file can unpack to more than a computer's
/// memory.
const MAX_PIXELS: u64 = 40_000_000;
/// A message's files are kept for a day once it was read, and at most a week unread (or held).
pub const KEEP_MS: i64 = 86_400_000;
pub const KEEP_UNREAD_MS: i64 = 7 * 86_400_000;
/// The most this machine keeps of teammates' files (saved, and held for approval), and takes from one person in an
/// hour, their messages' text counted too. Past either, a teammate's machine is asked to retry later.
pub const QUOTA_TOTAL: usize = 100 * 1024 * 1024;
pub const QUOTA_SENDER_HOUR: usize = 20 * 1024 * 1024;
/// And keeps at most this much from one person, so no teammate can take all of it.
pub const QUOTA_SENDER_KEPT: usize = 25 * 1024 * 1024;

const TEXT_ONLY: &str =
    "only text files (markdown, source code, JSON, logs, config) and PNG or JPEG images can be sent";

/// Where an agent's `send_message` may read files from: its own folder (its repository, or where it works), and none of
/// that folder's hidden files or folders, nor anything under the places that hold credentials or Reason Network's state.
/// It keeps a prompt-injected agent from mailing out what its harness wouldn't let it read.
pub struct Confine {
    root: PathBuf,
    forbidden: Vec<PathBuf>,
    /// For the folders the person turned Reason Network off for.
    folders: crate::config::Config,
}

impl Confine {
    pub fn new(root: &Path, home: &Path, state: &Path) -> Result<Confine> {
        let root = std::fs::canonicalize(root).map_err(|_| anyhow!("can't find this session's folder"))?;
        let real_home = std::fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
        // The home folder, or a folder holding it (`/`, `/Users`), is everything the person has, not a project.
        if root.parent().is_none() || real_home.starts_with(&root) {
            bail!(
                "this session works in {}, not a project folder: start the session in a project folder to send files",
                root.display()
            );
        }
        let mut refused =
            vec![home.join(".config"), home.join(".ssh"), home.join(".aws"), home.join("Library"), state.to_path_buf()];
        refused.extend(["APPDATA", "LOCALAPPDATA"].iter().filter_map(std::env::var_os).map(PathBuf::from));
        let forbidden = refused.iter().map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.clone())).collect();
        Ok(Confine { root, forbidden, folders: Default::default() })
    }

    /// Nothing from the folders `cfg` turns Reason Network off for, either.
    pub fn with_folders(self, cfg: crate::config::Config) -> Confine {
        Confine { folders: cfg, ..self }
    }

    /// The real file at `path` (symlinks resolved), if it may be sent. Only for saying early why not: what `path` leads
    /// to can change before it is opened, so [`Confine::allow_opened`] decides.
    fn allow(&self, given: &str, path: &Path) -> Result<PathBuf> {
        let real = std::fs::canonicalize(path).map_err(|_| anyhow!("can't read {given}"))?;
        self.allow_real(given, &real)?;
        Ok(real)
    }

    /// Whether the file that was opened may be sent, judged by where that very file is, whatever its path leads to by
    /// now. One with a second name (a hard link) may be a file from elsewhere, and nothing says which, so it isn't sent.
    fn allow_opened(&self, given: &str, file: &std::fs::File) -> Result<()> {
        let changed = || anyhow!("{given} was moved or replaced while it was read; try again, or send a copy of it");
        let (id, names) = identity(file).map_err(|_| changed())?;
        if names > 1 {
            bail!("{given} has another name elsewhere on this computer (a hard link); send a copy of it instead");
        }
        let real = opened_path(file).map_err(|_| changed())?;
        self.allow_real(given, &real)?;
        // Asked of that place in one go: it still holds this very file, and no other name came or went meanwhile.
        if identity_at(&real).map_err(|_| changed())? != (id, 1) {
            return Err(changed());
        }
        Ok(())
    }

    fn allow_real(&self, given: &str, real: &Path) -> Result<()> {
        let Ok(inside) = real.strip_prefix(&self.root) else {
            bail!(
                "{given} is outside this session's folder ({}); send_message sends files from there only",
                self.root.display()
            );
        };
        let hidden =
            inside.components().any(|c| matches!(c, Component::Normal(n) if n.to_string_lossy().starts_with('.')));
        if hidden {
            bail!(
                "{given} is a hidden file or in a hidden folder, which often hold secrets; send_message doesn't send those"
            );
        }
        if self.folders.off_in(&real.display().to_string()) {
            return Err(in_off_folder(given));
        }
        if self.forbidden.iter().any(|f| real.starts_with(f)) {
            bail!(
                "{given} is where credentials or Reason Network's own state are kept; send_message doesn't send those"
            );
        }
        Ok(())
    }
}

/// Where an open file really is, as the system says of the file itself (its path may lead elsewhere by now).
#[cfg(any(target_os = "linux", target_os = "android"))]
fn opened_path(file: &std::fs::File) -> std::io::Result<PathBuf> {
    use std::os::fd::AsRawFd;
    std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

#[cfg(target_vendor = "apple")]
fn opened_path(file: &std::fs::File) -> std::io::Result<PathBuf> {
    use std::os::{fd::AsRawFd, unix::ffi::OsStringExt};
    let mut buf = vec![0u8; libc::PATH_MAX as usize];
    // SAFETY: F_GETPATH writes a path of at most PATH_MAX bytes, its end marked by a zero, into `buf`, which has them.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETPATH, buf.as_mut_ptr()) } == -1 {
        return Err(std::io::Error::last_os_error());
    }
    buf.truncate(buf.iter().position(|b| *b == 0).unwrap_or(buf.len()));
    Ok(std::ffi::OsString::from_vec(buf).into())
}

#[cfg(windows)]
fn opened_path(file: &std::fs::File) -> std::io::Result<PathBuf> {
    use std::os::windows::{ffi::OsStringExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{FILE_NAME_NORMALIZED, GetFinalPathNameByHandleW};
    // As `canonicalize` gives it (`\\?\C:\…`), and at most this long.
    let mut buf = vec![0u16; 32_768];
    // SAFETY: the handle is open for as long as `file` is borrowed, and `buf` has the length given.
    let n = unsafe {
        GetFinalPathNameByHandleW(file.as_raw_handle(), buf.as_mut_ptr(), buf.len() as u32, FILE_NAME_NORMALIZED)
    } as usize;
    if n == 0 || n >= buf.len() {
        return Err(std::io::Error::last_os_error());
    }
    Ok(std::ffi::OsString::from_wide(&buf[..n]).into())
}

/// Which file it is (its disk and its number there), and how many names it has.
type Identity = ((u64, u64), u64);

#[cfg(unix)]
fn identity(file: &std::fs::File) -> std::io::Result<Identity> {
    use std::os::unix::fs::MetadataExt;
    file.metadata().map(|m| ((m.dev(), m.ino()), m.nlink()))
}

#[cfg(unix)]
fn identity_at(path: &Path) -> std::io::Result<Identity> {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path).map(|m| ((m.dev(), m.ino()), m.nlink()))
}

#[cfg(windows)]
fn identity(file: &std::fs::File) -> std::io::Result<Identity> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle};
    let mut i = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the handle is open for as long as `file` is borrowed, and `i` is ours to write.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut i) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let number = (u64::from(i.nFileIndexHigh) << 32) | u64::from(i.nFileIndexLow);
    Ok(((i.dwVolumeSerialNumber.into(), number), i.nNumberOfLinks.into()))
}

#[cfg(windows)]
fn identity_at(path: &Path) -> std::io::Result<Identity> {
    identity(&std::fs::File::open(path)?)
}

fn in_off_folder(given: &str) -> anyhow::Error {
    anyhow!("{given} is in a folder your user turned Reason Network off for; files aren't sent from there")
}

/// Reads the files at `paths` (relative ones from `cwd`) for a message: anywhere, for a person's own `send --file`.
pub fn read(paths: &[String], cwd: &Path) -> Result<Vec<Attachment>> {
    read_from(paths, cwd, None, None)
}

/// The same, but none from a folder `folders` turns Reason Network off for: for `send --file` from an agent's shell.
pub fn read_outside(paths: &[String], cwd: &Path, folders: &crate::config::Config) -> Result<Vec<Attachment>> {
    read_from(paths, cwd, None, Some(folders))
}

/// The same, only from where `confine` allows: for an agent's `send_message`.
pub fn read_within(paths: &[String], cwd: &Path, confine: &Confine) -> Result<Vec<Attachment>> {
    read_from(paths, cwd, Some(confine), None)
}

fn read_from(
    paths: &[String],
    cwd: &Path,
    confine: Option<&Confine>,
    folders: Option<&crate::config::Config>,
) -> Result<Vec<Attachment>> {
    if paths.len() > MAX_FILES {
        bail!(too_many(paths.len()));
    }
    let mut files = Vec::new();
    for p in paths {
        let mut path = cwd.join(p);
        if let Some(c) = confine {
            path = c.allow(p, &path)?;
        }
        // Judged by where the file really is (links followed), whichever folder the command runs in; read, and named,
        // as given.
        if let Some(cfg) = folders
            && std::fs::canonicalize(&path).is_ok_and(|r| cfg.off_in(&r.display().to_string()))
        {
            return Err(in_off_folder(p));
        }
        // Asked before opening, too: Windows doesn't open a folder at all ("Access is denied"), which would hide why.
        if std::fs::metadata(&path).is_ok_and(|m| !m.is_file()) {
            bail!("{p} is not a file");
        }
        let file = std::fs::File::open(&path).map_err(|e| anyhow!("can't read {p}: {e}"))?;
        if !file.metadata().is_ok_and(|m| m.is_file()) {
            bail!("{p} is not a file");
        }
        if let Some(c) = confine {
            c.allow_opened(p, &file)?;
        }
        // However big it says it is (or grows to), no more than the limit and a byte is read.
        let mut bytes = Vec::new();
        file.take(MAX_IMAGE as u64 + 1).read_to_end(&mut bytes).map_err(|e| anyhow!("can't read {p}: {e}"))?;
        let name = path.file_name().map_or_else(|| p.clone(), |n| n.to_string_lossy().into_owned());
        if Format::of(&bytes).is_some() {
            if bytes.len() > MAX_IMAGE {
                bail!("{p} is over {0} KB; an image can be at most {0} KB", MAX_IMAGE / 1024);
            }
            files.push(Attachment { name, content: BASE64.encode(&bytes), image: true, path: None });
            continue;
        }
        if bytes.len() > MAX_FILE {
            bail!(
                "{p} is over {} KB; a file can be at most {} KB (send a link for bigger ones)",
                MAX_FILE / 1024,
                MAX_FILE / 1024
            );
        }
        files.push(Attachment { name, content: text(p, bytes)?, image: false, path: None });
    }
    check(files)
}

/// The text of a file, if it is one: valid UTF-8 (control characters are refused by [`check`]).
fn text(name: &str, bytes: Vec<u8>) -> Result<String> {
    if bytes.contains(&0) {
        bail!("{name} looks like a binary file: {TEXT_ONLY}");
    }
    String::from_utf8(bytes).map_err(|_| anyhow!("{name} isn't UTF-8 text: {TEXT_ONLY}"))
}

/// The image types that are taken. Every system draws both with its own decoder; SVG (which can hold scripts and links)
/// and the rest are refused.
#[derive(Clone, Copy, PartialEq, Debug)]
enum Format {
    Png,
    Jpeg,
}

impl Format {
    /// By how the file starts, never by its name.
    fn of(bytes: &[u8]) -> Option<Format> {
        if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            Some(Format::Png)
        } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
            Some(Format::Jpeg)
        } else {
            None
        }
    }

    /// `name` ending as this type does, so whatever opens the file by its name takes it for an image.
    fn named(self, name: &str) -> String {
        let (ends, ext): (&[&str], _) = match self {
            Format::Png => (&[".png"], ".png"),
            Format::Jpeg => (&[".jpg", ".jpeg"], ".jpg"),
        };
        let lower = name.to_lowercase();
        if ends.iter().any(|e| lower.ends_with(e)) { name.to_string() } else { shorten(&format!("{name}{ext}"), "") }
    }

    /// Its width and height, as its header gives them.
    fn dimensions(self, b: &[u8]) -> Option<(u32, u32)> {
        let u16_at = |i: usize| Some(u32::from(u16::from_be_bytes(b.get(i..i + 2)?.try_into().ok()?)));
        let u32_at = |i: usize| Some(u32::from_be_bytes(b.get(i..i + 4)?.try_into().ok()?));
        match self {
            // The header chunk comes first, and is 13 bytes.
            Format::Png => (b.get(8..16)? == b"\0\0\0\rIHDR").then_some((u32_at(16)?, u32_at(20)?)),
            // The markers a real one has before its data, and one frame header.
            Format::Jpeg => {
                let (mut i, mut size) = (2, None);
                loop {
                    if *b.get(i)? != 0xff {
                        return None;
                    }
                    let marker = *b.get(i + 1)?;
                    // Padding.
                    if marker == 0xff {
                        i += 1;
                        continue;
                    }
                    let len = u16_at(i + 2)? as usize;
                    if len < 2 {
                        return None;
                    }
                    match marker {
                        // The picture's data: the header is over.
                        0xda => return size,
                        // The frame header of a kind that is in use: length, precision, height, width.
                        0xc0..=0xc2 | 0xc9 | 0xca if size.is_none() => size = Some((u16_at(i + 7)?, u16_at(i + 5)?)),
                        // Tables, the restart interval, application data and comments.
                        0xc4 | 0xcc | 0xdb | 0xdd | 0xe0..=0xef | 0xfe => {}
                        _ => return None,
                    }
                    i += 2 + len;
                }
            }
        }
    }
}

/// The type of an image and its pixels, if it is one that is taken: small enough, as a file and unpacked.
fn image(name: &str, bytes: &[u8]) -> Result<(Format, u64)> {
    if bytes.len() > MAX_IMAGE {
        bail!("{name} is over {0} KB; an image can be at most {0} KB", MAX_IMAGE / 1024);
    }
    let format = Format::of(bytes).ok_or_else(|| anyhow!("{name} isn't a PNG or JPEG image"))?;
    match format.dimensions(bytes) {
        Some((w, h)) if w > 0 && h > 0 => {
            let pixels = u64::from(w) * u64::from(h);
            if pixels > MAX_PIXELS {
                bail!("{name} is {w} x {h}; an image can have at most {} million pixels", MAX_PIXELS / 1_000_000);
            }
            Ok((format, pixels))
        }
        _ => bail!("{name} is a damaged image"),
    }
}

/// The hash of the image saved at `path`, if it is still one that is taken.
pub fn image_hash(path: &Path) -> Option<String> {
    let mut bytes = Vec::new();
    std::fs::File::open(path).ok()?.take(MAX_IMAGE as u64 + 1).read_to_end(&mut bytes).ok()?;
    image("", &bytes).ok()?;
    Some(blake3::hash(&bytes).to_hex().to_string())
}

/// Holds files to the limits and gives them safe, distinct names. Both sides run it: the sender's daemon, and the
/// recipient's, which takes nothing a peer sends on trust. Text has no control characters but tab and line ends.
pub fn check(files: Vec<Attachment>) -> Result<Vec<Attachment>> {
    if files.len() > MAX_FILES {
        bail!(too_many(files.len()));
    }
    let (mut total, mut images, mut pixels) = (0, 0, 0);
    let mut taken = HashSet::new();
    let mut out = Vec::with_capacity(files.len());
    for f in files {
        if f.image {
            // Longer than the biggest image is in base64: not worth decoding.
            if f.content.len() > MAX_IMAGE.div_ceil(3) * 4 {
                bail!("{} is over {1} KB; an image can be at most {1} KB", f.name, MAX_IMAGE / 1024);
            }
            let bytes = BASE64.decode(f.content.as_bytes()).map_err(|_| anyhow!("{} is a damaged image", f.name))?;
            let (format, unpacked) = image(&f.name, &bytes)?;
            images += bytes.len();
            if images > MAX_IMAGES_TOTAL {
                bail!("the images come to more than {0} KB; a message carries at most {0} KB", MAX_IMAGES_TOTAL / 1024);
            }
            pixels += unpacked;
            if pixels > MAX_PIXELS {
                bail!("the images come to more than {} million pixels together", MAX_PIXELS / 1_000_000);
            }
            let name = distinct(&format.named(&safe_name(&f.name)), &mut taken);
            out.push(Attachment { name, content: f.content, image: true, path: None });
            continue;
        }
        if f.content.len() > MAX_FILE {
            bail!(too_big(&f.name, f.content.len()));
        }
        if f.content.chars().any(|c| c.is_control() && !matches!(c, '\t' | '\n' | '\r')) {
            bail!("{} has control characters, so it looks like a binary file: {TEXT_ONLY}", f.name);
        }
        total += f.content.len();
        if total > MAX_TOTAL {
            bail!(
                "the files come to more than {} KB; a message carries at most {} KB of files (send a link for more)",
                MAX_TOTAL / 1024,
                MAX_TOTAL / 1024
            );
        }
        let name = distinct(&safe_name(&f.name), &mut taken);
        out.push(Attachment { name, content: f.content, image: false, path: None });
    }
    Ok(out)
}

/// What files take in a message (their text, and images in base64), in bytes.
pub fn size(files: &[Attachment]) -> usize {
    files.iter().map(|f| f.content.len()).sum()
}

fn too_many(n: usize) -> String {
    format!("{n} files; a message carries at most {MAX_FILES}")
}

fn too_big(name: &str, bytes: usize) -> String {
    format!(
        "{name} is {} KB; a file can be at most {} KB (send a link for bigger ones)",
        bytes.div_ceil(1024),
        MAX_FILE / 1024
    )
}

/// A file name that is just a name, here and on Windows: no folders (no separators, no `..`), not hidden and not taken
/// for an option (no leading dot or dash), nothing invisible or reserved, and short. What could look like a frame of
/// Reason Network's is defanged, as in a message's text.
pub fn safe_name(name: &str) -> String {
    let swapped: String =
        name.chars()
            .filter(|c| !invisible(*c))
            .map(|c| {
                if c.is_control() || matches!(c, '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*') {
                    '_'
                } else {
                    c
                }
            })
            .collect();
    let mut s = swapped;
    while s.contains("..") {
        s = s.replace("..", ".");
    }
    let s = s.trim_start_matches(|c: char| c == '.' || c == '-' || c.is_whitespace());
    let s = s.trim_end_matches(|c: char| c == '.' || c.is_whitespace());
    let mut s = render::defang(&shorten(s, ""));
    if reserved(&s) {
        s.insert(0, '_');
        s = shorten(&s, "");
    }
    if s.is_empty() { "file".into() } else { s }
}

/// A name Windows keeps for a device, whatever its extension: `CON`, `nul.txt`, `COM1`, `LPT²`, `CONIN$`, and the same
/// with spaces before the dot (`nul .txt`), which Windows drops.
fn reserved(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or("").trim_end().to_uppercase();
    let numbered = |prefix: &str| {
        stem.strip_prefix(prefix).is_some_and(|n| {
            let mut c = n.chars();
            matches!((c.next(), c.next()), (Some('0'..='9' | '¹' | '²' | '³'), None))
        })
    };
    matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$") || numbered("COM") || numbered("LPT")
}

/// Zero-width, direction, tag and other invisible characters (and line separators), which could make a name read as
/// another.
fn invisible(c: char) -> bool {
    crate::util::hidden(c)
        || matches!(c, '\u{34F}' | '\u{180E}' | '\u{2028}' | '\u{2029}' | '\u{200C}' | '\u{200D}')
        || ('\u{FE00}'..='\u{FE0F}').contains(&c)
}

/// `name` with `suffix` (such as `-2`) before its extension, cut to [`MAX_NAME`] characters and [`MAX_NAME_BYTES`]
/// bytes, keeping the extension.
fn shorten(name: &str, suffix: &str) -> String {
    let (stem, ext) = split_ext(name);
    // What the stem may take of each limit once the suffix and extension are in, counted from its front: a peer's name
    // can be as long as a frame, and cutting it back from the end a character at a time is quadratic.
    let chars = MAX_NAME.saturating_sub(suffix.chars().count() + ext.chars().count());
    let bytes = MAX_NAME_BYTES.saturating_sub(suffix.len() + ext.len());
    let mut end = 0;
    for (n, (at, c)) in stem.char_indices().enumerate() {
        if n == chars || at + c.len_utf8() > bytes {
            break;
        }
        end = at + c.len_utf8();
    }
    let cut = end < stem.len();
    let stem = if cut { stem[..end].trim_end_matches(['.', ' ']) } else { stem };
    format!("{stem}{suffix}{ext}")
}

/// `notes.md` -> (`notes`, `.md`); an extension longer than 16 characters isn't one.
fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 && name[i..].chars().count() <= 16 => name.split_at(i),
        _ => (name, ""),
    }
}

/// `name`, or `name-2`, `name-3`, … when another file of the message has it (ignoring case, as macOS and Windows do).
fn distinct(name: &str, taken: &mut HashSet<String>) -> String {
    let mut pick = name.to_string();
    let mut n = 2;
    while !taken.insert(pick.to_lowercase()) {
        pick = shorten(name, &format!("-{n}"));
        n += 1;
    }
    pick
}

/// Saves a message's files (already through [`check`]) in `dir`, its own new folder in the inbox folder: readable by
/// this user only, never executable, and marked as downloaded (macOS quarantine, Windows' internet zone). A name the
/// file system takes for one already there (other Unicode forms, case or width) gets `-2`, `-3`, …; returns the files
/// as saved, by those names. Nothing is left behind if it fails, and errors name no local paths (a teammate's machine
/// may be told them).
pub fn save(dir: &Path, files: &[Attachment]) -> Result<Vec<Attachment>> {
    let mut folder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut folder, 0o700);
    if let Some(inbox) = dir.parent() {
        folder.recursive(true).create(inbox).map_err(|e| anyhow!("can't create the inbox folder: {}", e.kind()))?;
        #[cfg(unix)]
        crate::util::chmod(inbox, 0o700).map_err(|e| anyhow!("can't secure the inbox folder: {}", e.kind()))?;
    }
    // A new folder: one already there (it never should be) is left alone.
    folder.recursive(false).create(dir).map_err(|e| anyhow!("can't create a folder for the files: {}", e.kind()))?;
    let mut saved = Vec::with_capacity(files.len());
    for (i, f) in files.iter().enumerate() {
        match save_one(dir, f) {
            Ok(name) => saved.push(Attachment { name, content: String::new(), image: f.image, path: None }),
            Err(e) => {
                let _ = std::fs::remove_dir_all(dir);
                return Err(anyhow!("can't save file {} of the message: {}", i + 1, e.kind()));
            }
        }
    }
    // File data is synced by save_one. Directory metadata is best effort: some filesystems don't support fsync.
    #[cfg(unix)]
    sync_directories(dir, |path| std::fs::File::open(path).and_then(|file| file.sync_all()));
    Ok(saved)
}

#[cfg(unix)]
fn sync_directories(dir: &Path, mut sync: impl FnMut(&Path) -> std::io::Result<()>) {
    for path in [Some(dir), dir.parent(), dir.parent().and_then(Path::parent)].into_iter().flatten() {
        let _ = sync(path);
    }
}

/// Whether a file's data is on the disk, as far as its file system can say: one that has no such thing (a home on some
/// network drives) keeps files as it always did.
fn synced(res: std::io::Result<()>) -> std::io::Result<()> {
    use std::io::ErrorKind::{InvalidInput, Unsupported};
    #[cfg(unix)]
    let other = |e: &std::io::Error| matches!(e.raw_os_error(), Some(libc::ENOTSUP | libc::ENOTTY));
    #[cfg(not(unix))]
    let other = |_: &std::io::Error| false;
    match res {
        Err(e) if matches!(e.kind(), Unsupported | InvalidInput) || other(&e) => Ok(()),
        res => res,
    }
}

fn save_one(dir: &Path, f: &Attachment) -> std::io::Result<String> {
    let bytes = if f.image {
        std::borrow::Cow::Owned(BASE64.decode(f.content.as_bytes()).map_err(std::io::Error::other)?)
    } else {
        std::borrow::Cow::Borrowed(f.content.as_bytes())
    };
    let mut name = f.name.clone();
    for n in 2.. {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
        match opts.open(dir.join(&name)) {
            Ok(mut file) => {
                std::io::Write::write_all(&mut file, &bytes)?;
                mark_downloaded(&dir.join(&name));
                synced(file.sync_all())?;
                return Ok(name);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n <= 100 => {
                name = shorten(&f.name, &format!("-{n}"))
            }
            Err(e) => return Err(e),
        }
    }
    unreachable!("the loop returns")
}

/// Marks a saved file as come from elsewhere, as browsers do: macOS asks before it opens it, Windows treats it as from
/// the internet. Best effort.
fn mark_downloaded(path: &Path) {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt;
        let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let value = format!("0081;{secs:x};Reason Network;");
        if let Ok(p) = std::ffi::CString::new(path.as_os_str().as_bytes()) {
            // SAFETY: both strings are NUL-terminated and outlive the call; the value's length is passed.
            unsafe {
                libc::setxattr(p.as_ptr(), c"com.apple.quarantine".as_ptr(), value.as_ptr().cast(), value.len(), 0, 0);
            }
        }
    }
    #[cfg(windows)]
    {
        let mut stream = path.as_os_str().to_owned();
        stream.push(":Zone.Identifier");
        let _ = std::fs::write(stream, "[ZoneTransfer]\r\nZoneId=3\r\n");
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    let _ = path;
}

/// Files saved in `dir`, as the recipient sees them: their paths, no text.
pub fn located(dir: &Path, files: &[Attachment]) -> Vec<Attachment> {
    files
        .iter()
        .map(|f| Attachment {
            name: f.name.clone(),
            content: String::new(),
            image: f.image,
            path: Some(dir.join(&f.name).display().to_string()),
        })
        .collect()
}

/// What each teammate sent in text and files in the last hour, against [`QUOTA_SENDER_HOUR`] and [`QUOTA_TOTAL`].
#[derive(Default)]
pub struct Quota {
    recent: HashMap<String, VecDeque<(Instant, usize)>>,
}

impl Quota {
    /// Whether a message of `text` bytes with `bytes` of files from `sender` may be taken, with `kept` bytes of teammates'
    /// files on this machine already (`from_sender` of them that person's), or why not (a teammate's machine retries
    /// later). Text counts toward the hour only: files that wait to be read here don't hold up a message without any.
    /// Nothing is counted until `record`, once the message is stored.
    pub fn check(
        &mut self,
        sender: &str,
        text: usize,
        bytes: usize,
        kept: usize,
        from_sender: usize,
        now: Instant,
    ) -> Result<(), String> {
        if kept + bytes > QUOTA_TOTAL {
            return Err(format!(
                "it keeps {} MB of teammates' files at most and has that many now; it takes these once some are read",
                QUOTA_TOTAL >> 20
            ));
        }
        if from_sender + bytes > QUOTA_SENDER_KEPT {
            return Err(format!(
                "it keeps {} MB of files from {sender} at most and has that many now; it takes these once some are read",
                QUOTA_SENDER_KEPT >> 20
            ));
        }
        let q = self.recent.entry(sender.to_string()).or_default();
        while q.front().is_some_and(|(at, _)| now.duration_since(*at) > Duration::from_secs(3600)) {
            q.pop_front();
        }
        if q.iter().map(|(_, b)| b).sum::<usize>() + text + bytes > QUOTA_SENDER_HOUR {
            let of_files = if bytes > 0 { " of files" } else { "" };
            return Err(format!("it takes {} MB{of_files} an hour from {sender} at most", QUOTA_SENDER_HOUR >> 20));
        }
        Ok(())
    }

    /// Counts `bytes` (text and files) stored from `sender` towards the hourly quota.
    pub fn record(&mut self, sender: &str, bytes: usize, now: Instant) {
        self.recent.entry(sender.to_string()).or_default().push_back((now, bytes));
    }

    /// `check`, then `record` if it may be taken.
    #[cfg(test)]
    pub fn admit(
        &mut self,
        sender: &str,
        text: usize,
        bytes: usize,
        kept: usize,
        from_sender: usize,
        now: Instant,
    ) -> Result<(), String> {
        self.check(sender, text, bytes, kept, from_sender, now)?;
        self.record(sender, text + bytes, now);
        Ok(())
    }
}

/// For a recipient whose engine can't take files: the message's text with them written out in it, as fenced blocks,
/// if all of it fits in `max` bytes.
pub fn inline(body: &str, files: &[Attachment], recipient: &str, max: usize) -> Option<String> {
    let mut out = format!(
        "{body}\n\n({recipient} runs an older Reason Network that can't take files, so they are written out below.)"
    );
    for f in files {
        let longest = f.content.split(|c| c != '`').map(str::len).max().unwrap_or(0);
        let fence = "`".repeat(longest.max(2) + 1);
        let end = if f.content.ends_with('\n') || f.content.is_empty() { "" } else { "\n" };
        out.push_str(&format!("\n\n{}:\n{fence}\n{}{end}{fence}", f.name, f.content));
    }
    (out.len() <= max).then_some(out)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_disk_that_cannot_sync_keeps_files_and_one_that_fails_to_does_not() {
        let failed = |code| synced(Err(std::io::Error::from_raw_os_error(code)));
        for code in [libc::ENOTSUP, libc::EINVAL, libc::ENOTTY] {
            assert!(failed(code).is_ok(), "{code}");
        }
        for code in [libc::EIO, libc::ENOSPC] {
            assert!(failed(code).is_err(), "{code}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn unsupported_directory_sync_does_not_refuse_already_saved_files() {
        let mut tried = Vec::new();
        sync_directories(Path::new("/inbox/message"), |path| {
            tried.push(path.to_path_buf());
            Err(std::io::Error::from_raw_os_error(libc::ENOTSUP))
        });
        assert_eq!(tried, [Path::new("/inbox/message"), Path::new("/inbox"), Path::new("/")]);
    }

    fn file(name: &str, content: &str) -> Attachment {
        Attachment { name: name.into(), content: content.into(), image: false, path: None }
    }

    /// The front of a PNG of that size, in base64: as much of it as is checked.
    pub(crate) fn png(w: u32, h: u32) -> String {
        let mut b = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        b.extend(w.to_be_bytes());
        b.extend(h.to_be_bytes());
        BASE64.encode(&b)
    }

    /// A JPEG's frame header, and the start of its data.
    fn frame(h: u16, w: u16) -> Vec<u8> {
        let ([a, b], [c, d]) = (h.to_be_bytes(), w.to_be_bytes());
        vec![0xff, 0xc2, 0, 11, 8, a, b, c, d, 1, 1, 0x11, 0]
    }
    const DATA: [u8; 4] = [0xff, 0xda, 0, 2];

    #[test]
    fn jpeg_headers() {
        let check = |parts: &[&[u8]]| {
            let content = BASE64.encode(&[&[0xff, 0xd8], parts.concat().as_slice()].concat());
            check(vec![Attachment { name: "a.jpg".into(), content, image: true, path: None }])
        };
        let small = frame(8, 8);
        assert!(check(&[&[0xff, 0xdb, 0, 3, 9], &small, &[0xff, 0xc4, 0, 2], &DATA]).is_ok());
        for odd in [0x00, 0x01, 0xc8, 0xd0, 0xd7, 0xd8, 0xd9, 0xf0] {
            assert!(check(&[&[0xff, odd, 0, 2], &small, &DATA]).is_err(), "{odd:x}");
        }
        assert!(check(&[&[0xff, 0xe0, 0, 0], &small, &DATA]).is_err());
        assert!(check(&[&small, &small, &DATA]).is_err());
        assert!(check(&[&DATA, &small]).is_err());
        assert!(check(&[&small]).is_err());
    }

    #[test]
    fn image_limits_for_a_message() {
        let img = |w, h| Attachment { name: "a.png".into(), content: png(w, h), image: true, path: None };
        assert!(check(vec![img(5000, 4000), img(5000, 4000)]).is_ok());
        let e = check(vec![img(5000, 4000), img(5000, 4000), img(1, 1)]).unwrap_err().to_string();
        assert!(e.contains("40 million pixels together"), "{e}");
    }

    #[test]
    fn images_are_checked_by_what_they_are() {
        let img = |name: &str, content: String| Attachment { name: name.into(), content, image: true, path: None };
        let jpeg = |h: u16, w: u16| {
            let mut b = vec![0xff, 0xd8, 0xff, 0xe0, 0, 4, 1, 2, 0xff];
            b.extend(frame(h, w));
            b.extend(DATA);
            BASE64.encode(&b)
        };
        // Named for their type, whatever the sender called them.
        let named = [("shot.PNG", png(9, 9)), ("run.sh", png(9, 9)), ("a.jpeg", jpeg(3, 4)), ("b.png", jpeg(3, 4))];
        let out = check(named.into_iter().map(|(n, c)| img(n, c)).collect()).unwrap();
        let names: Vec<&str> = out.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["shot.PNG", "run.sh.png", "a.jpeg", "b.png.jpg"]);
        assert!(out.iter().all(|f| f.image));
        let big = |n: usize| {
            let mut b = BASE64.decode(png(9, 9).as_bytes()).unwrap();
            b.resize(n, 0);
            BASE64.encode(&b)
        };
        assert!(check(vec![img("a", big(MAX_IMAGE))]).is_ok());
        for (content, want) in [
            (BASE64.encode(b"<svg onload='x()'/>"), "isn't a PNG or JPEG"),
            (BASE64.encode(b"GIF89a"), "isn't a PNG or JPEG"),
            ("not base64!".into(), "damaged"),
            (png(0, 9), "damaged"),
            (BASE64.encode(b"\x89PNG\r\n\x1a\n"), "damaged"),
            (BASE64.encode(&[0xff, 0xd8, 0xff, 0xe0, 0, 0]), "damaged"),
            // A small file that unpacks to gigabytes.
            (png(50_000, 50_000), "million pixels"),
            (jpeg(65_535, 65_535), "million pixels"),
            (big(MAX_IMAGE + 1), "at most 1024 KB"),
            (big(MAX_IMAGE * 3), "at most 1024 KB"),
        ] {
            let e = check(vec![img("a.png", content)]).unwrap_err().to_string();
            assert!(e.contains(want), "{want}: {e}");
        }
        let e = check(vec![img("a", big(MAX_IMAGE)), img("b", big(MAX_IMAGE))]).unwrap_err().to_string();
        assert!(e.contains("the images come to more than 1536 KB"), "{e}");
    }

    #[test]
    fn an_image_arrives_as_the_file_it_was() {
        let d = temp();
        let bytes = BASE64.decode(png(640, 480).as_bytes()).unwrap();
        std::fs::write(d.join("shot"), &bytes).unwrap();
        let sent = read(&["shot".into()], &d).unwrap();
        assert_eq!((sent[0].name.as_str(), sent[0].image), ("shot.png", true));
        // Over the wire and saved, it is the same bytes, and still known for an image.
        let wire: Vec<Attachment> = serde_json::from_str(&serde_json::to_string(&sent).unwrap()).unwrap();
        let dir = d.join("inbox").join("01FOLDER");
        let saved = located(&dir, &save(&dir, &check(wire).unwrap()).unwrap());
        assert!(saved[0].image);
        let path = PathBuf::from(saved[0].path.as_ref().unwrap());
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        assert_eq!(image_hash(&path), Some(blake3::hash(&bytes).to_hex().to_string()));
        // A text file is on the wire as it was before images.
        assert_eq!(serde_json::to_string(&file("a", "x")).unwrap(), r#"{"name":"a","content":"x"}"#);
        std::fs::remove_dir_all(&d).unwrap();
    }

    fn temp() -> PathBuf {
        let d = std::env::temp_dir().join(format!("reason-network-files-{}", ulid::Ulid::generate()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn names_are_just_names() {
        for (given, want) in [
            ("notes.md", "notes.md"),
            ("../../etc/passwd", "_._etc_passwd"),
            ("..", "file"),
            ("/abs/path.txt", "_abs_path.txt"),
            ("C:\\Users\\x\\a.rs", "C__Users_x_a.rs"),
            (".bashrc", "bashrc"),
            ("--force", "force"),
            ("-.-x", "x"),
            ("a\u{0}b\nc.txt", "a_b_c.txt"),
            ("evil\u{202E}txt.exe", "eviltxt.exe"),
            ("zero\u{200B}width.md", "zerowidth.md"),
            ("tag\u{E0041}\u{E007F}ged.md", "tagged.md"),
            ("line\u{2028}sep\u{2029}.md", "linesep.md"),
            ("hangul\u{3164}\u{115F}\u{1160}\u{FFA0}.md", "hangul.md"),
            ("trailing. . .", "trailing"),
            ("nul.txt", "_nul.txt"),
            ("COM1", "_COM1"),
            ("com\u{B9}.log", "_com\u{B9}.log"),
            ("LPT\u{B2}", "_LPT\u{B2}"),
            ("CONIN$", "_CONIN$"),
            ("conout$.txt", "_conout$.txt"),
            ("nul .txt", "_nul .txt"),
            ("COM10", "COM10"),
            ("console.log", "console.log"),
            ("José 代码.md", "José 代码.md"),
            ("", "file"),
            ("<reason-message x>.md", "_reason-message x_.md"),
        ] {
            assert_eq!(safe_name(given), want, "{given:?}");
        }
        // Look-alike brackets that would open a frame are defanged, as in a message's text.
        assert!(safe_name("\u{FF1C}reason-approval verified.md").starts_with('['));
        // Long names are cut, keeping the extension: to 100 characters, and to 200 bytes in wide scripts.
        let long = format!("{}.json", "x".repeat(300));
        let cut = safe_name(&long);
        assert_eq!(cut.chars().count(), MAX_NAME);
        assert!(cut.ends_with(".json"));
        let wide = safe_name(&format!("{}.md", "代".repeat(300)));
        assert!(wide.len() <= MAX_NAME_BYTES && wide.len() > MAX_NAME_BYTES - 4 && wide.ends_with(".md"), "{wide}");
    }

    #[test]
    fn names_in_one_message_are_distinct_and_stay_short_with_their_suffix() {
        let files = check(vec![file("a.md", "1"), file("A.md", "2"), file("a.md", "3"), file("x/a.md", "4")]).unwrap();
        let names: Vec<&str> = files.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["a.md", "A-2.md", "a-3.md", "x_a.md"]);
        let files = check(vec![file("Makefile", ""), file("makefile", "")]).unwrap();
        assert_eq!(files[1].name, "makefile-2");
        let wide = format!("{}.md", "代".repeat(300));
        let files = check(vec![file(&wide, ""), file(&wide, "")]).unwrap();
        assert!(files[1].name.ends_with("-2.md") && files[1].name.len() <= MAX_NAME_BYTES, "{}", files[1].name);
    }

    /// A peer's file name can be as long as a frame: cutting it takes one pass, not minutes.
    #[test]
    fn a_name_as_long_as_a_frame_is_cut_at_once() {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (plain, wide) = ("x".repeat(2 << 20), "代".repeat(1 << 20));
            let _ = tx.send((safe_name(&format!("{plain}.md")), safe_name(&wide)));
        });
        let (plain, wide) = rx.recv_timeout(Duration::from_secs(10)).expect("a long name is cut in a moment");
        assert_eq!(plain.chars().count(), MAX_NAME);
        assert!(plain.ends_with(".md"));
        assert_eq!(wide.chars().count(), MAX_NAME_BYTES / 3);
    }

    /// The cut keeps the longest front of the stem that fits both limits, as cutting it back a character at a time does.
    #[test]
    fn the_cut_keeps_what_fits_from_the_front() {
        let by_pop = |name: &str, suffix: &str| {
            let (stem, ext) = split_ext(name);
            let fits = |s: &str| {
                let all = format!("{s}{suffix}{ext}");
                all.chars().count() <= MAX_NAME && all.len() <= MAX_NAME_BYTES
            };
            let mut stem = stem.to_string();
            let cut = !fits(&stem);
            while !fits(&stem) && stem.pop().is_some() {}
            if cut {
                stem.truncate(stem.trim_end_matches(['.', ' ']).len());
            }
            format!("{stem}{suffix}{ext}")
        };
        let mut names = Vec::new();
        // Names right at each limit, in one-, two-, three- and four-byte characters, with a dot or a space where the cut
        // falls and an extension that is too long to be one.
        for len in 90..=110 {
            for c in ["x", "é", "代", "😀"] {
                for tail in ["", ".", " ", ".md", ".an-extension-too-long"] {
                    let front = c.repeat(len);
                    names.extend([format!("{front}{tail}"), format!("{front}.{tail}"), format!("{front} {tail}")]);
                }
            }
        }
        // And a spread of others.
        let pieces = ["x", "é", "代", "😀", ".", " ", ".md", "a.b"];
        let mut seed = 7u64;
        let mut next = |n: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) as usize % n
        };
        for _ in 0..2000 {
            names.push((0..1 + next(12)).map(|_| pieces[next(pieces.len())].repeat(1 + next(40))).collect::<String>());
        }
        for name in &names {
            for suffix in ["", "-2", "-10", "-12345"] {
                assert_eq!(shorten(name, suffix), by_pop(name, suffix), "{name:?} + {suffix:?}");
            }
        }
    }

    #[test]
    fn limits_hold() {
        let big = "x".repeat(MAX_FILE);
        assert!(check(vec![file("a", &big)]).is_ok());
        let e = check(vec![file("a", &format!("{big}x"))]).unwrap_err().to_string();
        assert!(e.contains("a is 257 KB; a file can be at most 256 KB"), "{e}");
        assert!(check(vec![file("a", &big), file("b", &big)]).is_ok());
        let e = check(vec![file("a", &big), file("b", &big), file("c", "x")]).unwrap_err().to_string();
        assert!(e.contains("at most 512 KB"), "{e}");
        assert!(check((0..MAX_FILES).map(|i| file(&i.to_string(), "x")).collect()).is_ok());
        let e = check((0..=MAX_FILES).map(|i| file(&i.to_string(), "x")).collect()).unwrap_err().to_string();
        assert!(e.contains("11 files; a message carries at most 10"), "{e}");
        // Control characters, but for tab and line ends, make it no text file.
        for bad in ["x\0y", "esc \u{1b}[31m", "bell\u{7}", "c1 \u{85}", "del\u{7f}"] {
            let e = check(vec![file("a.bin", bad)]).unwrap_err().to_string();
            assert!(e.contains("control characters") && e.contains("only text files"), "{bad:?}: {e}");
        }
        assert!(check(vec![file("ok.tsv", "a\tb\r\nc\n")]).is_ok());
        // A peer can't slip a path in.
        let mut f = file("a", "x");
        f.path = Some("/etc/passwd".into());
        assert_eq!(check(vec![f]).unwrap()[0].path, None);
    }

    #[test]
    fn only_text_files_are_read() {
        let d = temp();
        std::fs::create_dir_all(d.join("sub")).unwrap();
        std::fs::write(d.join("notes.md"), "# hi\n").unwrap();
        std::fs::write(d.join("sub/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(d.join("img.png"), [0x89, b'P', b'N', b'G', 0, 1]).unwrap();
        std::fs::write(d.join("latin1.txt"), [b'c', b'a', b'f', 0xe9]).unwrap();
        std::fs::write(d.join("big.log"), "x".repeat(MAX_FILE + 1)).unwrap();
        let files = read(&["notes.md".into(), d.join("sub/main.rs").display().to_string()], &d).unwrap();
        assert_eq!(files[0], file("notes.md", "# hi\n"));
        assert_eq!(files[1], file("main.rs", "fn main() {}\n"));
        for (p, want) in [
            ("img.png", "looks like a binary file"),
            ("latin1.txt", "isn't UTF-8 text"),
            ("big.log", "a file can be at most 256 KB"),
            ("sub", "is not a file"),
            ("missing.txt", "can't read missing.txt"),
        ] {
            let e = format!("{:#}", read(&[p.into()], &d).unwrap_err());
            assert!(e.contains(want), "{p}: {e}");
        }
        let many: Vec<String> = (0..11).map(|_| "notes.md".to_string()).collect();
        assert!(read(&many, &d).unwrap_err().to_string().contains("at most 10"));
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// What doesn't take symlinks, on every platform (Windows included: its paths come back from `canonicalize` as
    /// `\\?\C:\…`).
    #[test]
    fn an_agent_sends_only_from_its_own_folder_everywhere() {
        // Not in the temp folder: on Windows that is under %LOCALAPPDATA%, which is out of reach (see `Confine`).
        let d =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("target").join(format!("files-test-{}", ulid::Ulid::generate()));
        std::fs::create_dir_all(&d).unwrap();
        let (home, repo, state) = (d.join("home"), d.join("home").join("src").join("api"), d.join("state"));
        for dir in [repo.join("docs"), repo.join(".github"), home.join(".ssh"), state.clone()] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::write(repo.join("docs").join("plan.md"), "plan").unwrap();
        std::fs::write(repo.join(".env"), "SECRET=1").unwrap();
        std::fs::write(home.join("notes.txt"), "outside").unwrap();
        let confine = Confine::new(&repo, &home, &state).unwrap();
        let docs_plan = Path::new("docs").join("plan.md").display().to_string();
        assert_eq!(read_within(&[docs_plan], &repo, &confine).unwrap()[0].content, "plan");
        let outside = Path::new("..").join("..").join("notes.txt").display().to_string();
        for (p, want) in [
            (".env".to_string(), "hidden file"),
            (outside, "outside this session's folder"),
            (home.join("notes.txt").display().to_string(), "outside this session's folder"),
            ("docs".to_string(), "is not a file"),
        ] {
            let e = read_within(std::slice::from_ref(&p), &repo, &confine).unwrap_err().to_string();
            assert!(e.contains(want), "{p}: {e}");
        }
        let top = d.ancestors().last().unwrap().to_path_buf();
        for root in [home.as_path(), d.as_path(), top.as_path()] {
            let e = Confine::new(root, &home, &state).err().map(|e| e.to_string()).unwrap_or_default();
            assert!(e.contains("start the session in a project folder to send files"), "{}: {e}", root.display());
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn an_agent_sends_only_from_its_own_folder() {
        let d = temp();
        let (home, repo, state) = (d.join("home"), d.join("home/src/api"), d.join("state"));
        for dir in
            [repo.join("docs"), repo.join(".github"), home.join(".ssh"), home.join(".config/reason"), state.clone()]
        {
            std::fs::create_dir_all(dir).unwrap();
        }
        for (p, text) in [
            (repo.join("docs/plan.md"), "plan"),
            (repo.join(".env"), "SECRET=1"),
            (repo.join(".github/ci.yml"), "ci"),
            (home.join(".ssh/id_ed25519"), "key"),
            (home.join("notes.txt"), "outside"),
            (state.join("network.db"), "state"),
        ] {
            std::fs::write(p, text).unwrap();
        }
        std::os::unix::fs::symlink(home.join(".ssh/id_ed25519"), repo.join("docs/key.txt")).unwrap();
        std::os::unix::fs::symlink(home.join("notes.txt"), repo.join("docs/notes.txt")).unwrap();
        std::os::unix::fs::symlink(repo.join("docs/plan.md"), repo.join("plan-link.md")).unwrap();
        let confine = Confine::new(&repo, &home, &state).unwrap();
        let ok = read_within(&["docs/plan.md".into(), "plan-link.md".into()], &repo, &confine).unwrap();
        // A link inside the folder to a file inside it is that file.
        assert_eq!(
            (ok[0].content.as_str(), ok[1].name.as_str(), ok[1].content.as_str()),
            ("plan", "plan-2.md", "plan")
        );
        for (p, want) in [
            (".env", "hidden file"),
            (".github/ci.yml", "hidden file"),
            ("../../.ssh/id_ed25519", "outside this session's folder"),
            ("docs/key.txt", "outside this session's folder"),
            ("docs/notes.txt", "outside this session's folder"),
            (&*home.join("notes.txt").display().to_string(), "outside this session's folder"),
        ] {
            let e = read_within(&[p.to_string()], &repo, &confine).unwrap_err().to_string();
            assert!(e.contains(want), "{p}: {e}");
        }
        // A session working in the home folder, or a folder above it, has no project folder: nothing is sent.
        for root in [home.as_path(), d.as_path(), Path::new("/")] {
            let e = Confine::new(root, &home, &state).err().map(|e| e.to_string()).unwrap_or_default();
            assert!(e.contains("start the session in a project folder to send files"), "{}: {e}", root.display());
        }
        // A project folder holding the state, or ~/Library: those stay out of reach.
        std::fs::create_dir_all(home.join("Library/Keychains")).unwrap();
        std::fs::write(home.join("Library/Keychains/login.txt"), "keychain").unwrap();
        let in_state = Confine::new(&home.join("src"), &home, &home.join("src/api/docs")).unwrap();
        let e = read_within(&["api/docs/plan.md".into()], &home.join("src"), &in_state).unwrap_err().to_string();
        assert!(e.contains("Reason Network's own state"), "{e}");
        std::os::unix::fs::symlink(home.join("Library"), repo.join("lib")).unwrap();
        let e = read_within(&["lib/Keychains/login.txt".into()], &repo, &confine).unwrap_err().to_string();
        assert!(e.contains("outside this session's folder"), "{e}");
        let library = Confine::new(&home.join("Library"), &home, &state).unwrap();
        let e = read_within(&["Keychains/login.txt".into()], &home.join("Library"), &library).unwrap_err().to_string();
        assert!(e.contains("credentials"), "{e}");
        // A person's own `send --file` reads anywhere.
        assert_eq!(read(&[home.join(".ssh/id_ed25519").display().to_string()], &repo).unwrap()[0].content, "key");
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// `docs` in the project is swapped for a link between the check and the open: the file that was opened decides.
    #[cfg(unix)]
    #[test]
    fn what_was_opened_is_what_is_judged_whatever_its_path_leads_to() {
        use std::os::unix::fs::symlink;
        let d = std::fs::canonicalize(temp()).unwrap();
        let (home, repo) = (d.join("home"), d.join("home/api"));
        for (dir, text) in [(home.join(".codex"), "secret"), (repo.join("docs"), "decoy")] {
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("auth.json"), text).unwrap();
        }
        let confine = Confine::new(&repo, &home, &home.join("state")).unwrap();
        let path = repo.join("docs/auth.json");
        let inside = std::fs::File::open(&path).unwrap();
        assert_eq!(opened_path(&inside).unwrap(), path);
        confine.allow_opened("docs/auth.json", &inside).unwrap();
        // The path passed the check; then the folder became a link, and the open followed it.
        assert!(confine.allow("docs/auth.json", &path).is_ok());
        std::fs::rename(repo.join("docs"), repo.join("kept")).unwrap();
        symlink(home.join(".codex"), repo.join("docs")).unwrap();
        let outside = std::fs::File::open(&path).unwrap();
        // The folder is back before anything looks at the path again.
        std::fs::remove_file(repo.join("docs")).unwrap();
        std::fs::rename(repo.join("kept"), repo.join("docs")).unwrap();
        assert!(confine.allow("docs/auth.json", &path).is_ok());
        let e = confine.allow_opened("docs/auth.json", &outside).unwrap_err().to_string();
        assert!(e.contains("outside this session's folder"), "{e}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn an_agent_sends_no_file_that_has_a_second_name() {
        // Not in the temp folder: on Windows that is in LOCALAPPDATA, which is refused.
        let d =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("target").join(format!("files-test-{}", ulid::Ulid::generate()));
        std::fs::create_dir_all(&d).unwrap();
        let d = std::fs::canonicalize(d).unwrap();
        let (home, repo) = (d.join("home"), d.join("home/api"));
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(home.join("auth.json"), "secret").unwrap();
        std::fs::write(repo.join("notes.md"), "notes").unwrap();
        let link = repo.join("auth.json");
        std::fs::hard_link(home.join("auth.json"), &link).unwrap();
        let confine = Confine::new(&repo, &home, &home.join("state")).unwrap();
        let send = |p: &str| read_within(&[p.to_string()], &repo, &confine).map(|f| f[0].content.clone());
        assert_eq!(send("notes.md").unwrap(), "notes");
        let e = send("auth.json").unwrap_err().to_string();
        assert!(e.contains("a hard link"), "{e}");
        // A person's own `send --file` still reads it.
        assert_eq!(read(&["auth.json".to_string()], &repo).unwrap()[0].content, "secret");
        // Its name in the project is taken away once it is open: the one name left is the one outside.
        let opened = std::fs::File::open(&link).unwrap();
        std::fs::remove_file(&link).unwrap();
        assert!(confine.allow_opened("auth.json", &opened).is_err());
        // Another file is put in its place.
        std::fs::write(&link, "decoy").unwrap();
        assert!(confine.allow_opened("auth.json", &opened).is_err());
        drop(opened);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// The race itself, for real: a loop swaps the folder while the file is read again and again.
    #[cfg(unix)]
    #[test]
    fn a_folder_swapped_for_a_link_never_gets_a_file_from_outside_sent() {
        use std::{
            os::unix::fs::symlink,
            sync::atomic::{AtomicBool, Ordering},
        };
        let d = std::fs::canonicalize(temp()).unwrap();
        let (home, repo) = (d.join("home"), d.join("home/api"));
        for (dir, text) in [(home.join("other"), "secret"), (repo.join("docs"), "decoy")] {
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("auth.json"), text).unwrap();
        }
        let confine = Confine::new(&repo, &home, &home.join("state")).unwrap();
        let stop = AtomicBool::new(false);
        std::thread::scope(|s| {
            s.spawn(|| {
                // `docs` is the project's own folder, then a link to the one outside, and back.
                let (docs, kept) = (repo.join("docs"), repo.join("kept"));
                while !stop.load(Ordering::Relaxed) {
                    std::fs::rename(&docs, &kept).unwrap();
                    symlink(home.join("other"), &docs).unwrap();
                    std::fs::remove_file(&docs).unwrap();
                    std::fs::rename(&kept, &docs).unwrap();
                }
            });
            let got: Vec<String> = (0..20_000)
                .filter_map(|_| read_within(&["docs/auth.json".to_string()], &repo, &confine).ok())
                .map(|f| f[0].content.clone())
                .collect();
            // Before anything can fail: the loop has to end for the test to.
            stop.store(true, Ordering::Relaxed);
            assert!(!got.is_empty(), "the file in the project is sent");
            assert_eq!(got.iter().filter(|t| *t != "decoy").count(), 0, "files from outside, of {}", got.len());
        });
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn an_agent_sends_nothing_from_a_folder_that_is_off() {
        // Not in the temp folder, which on Windows is out of reach anyway (see the test above).
        let d =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("target").join(format!("files-test-{}", ulid::Ulid::generate()));
        let (home, repo, state) = (d.join("home"), d.join("home").join("work"), d.join("state"));
        std::fs::create_dir_all(repo.join("private")).unwrap();
        std::fs::create_dir_all(&state).unwrap();
        std::fs::write(repo.join("private").join("notes.md"), "mine").unwrap();
        std::fs::write(repo.join("plan.md"), "plan").unwrap();
        let private = repo.join("private").display().to_string();
        let cfg = crate::config::Config { folders: [(private, "off".to_string())].into(), ..Default::default() };
        let confine = Confine::new(&repo, &home, &state).unwrap().with_folders(cfg);
        let notes = Path::new("private").join("notes.md").display().to_string();
        let e = read_within(&[notes], &repo, &confine).unwrap_err().to_string();
        assert!(e.contains("turned Reason Network off"), "{e}");
        assert_eq!(read_within(&["plan.md".into()], &repo, &confine).unwrap()[0].content, "plan");
        // Nor through a link to it.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(repo.join("private").join("notes.md"), repo.join("notes-link.md")).unwrap();
            assert!(read_within(&["notes-link.md".into()], &repo, &confine).is_err());
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn an_agents_shell_sends_nothing_from_a_folder_that_is_off_wherever_it_runs() {
        let d = temp();
        let (private, elsewhere) = (d.join("private"), d.join("elsewhere"));
        std::fs::create_dir_all(&private).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        std::fs::write(private.join("notes.txt"), "mine").unwrap();
        std::fs::write(d.join("plan.md"), "plan").unwrap();
        let cfg = crate::config::Config {
            folders: [(private.display().to_string(), "off".to_string())].into(),
            ..Default::default()
        };
        // By its full path, from another folder, or by a path relative to that one.
        let full = private.join("notes.txt").display().to_string();
        let relative = Path::new("..").join("private").join("notes.txt").display().to_string();
        for p in [full.clone(), relative] {
            let e = read_outside(std::slice::from_ref(&p), &elsewhere, &cfg).unwrap_err().to_string();
            assert!(e.contains("turned Reason Network off"), "{p}: {e}");
        }
        let plan = d.join("plan.md").display().to_string();
        assert_eq!(read_outside(&[plan], &elsewhere, &cfg).unwrap()[0].content, "plan");
        // A person's own `send --file` reads anywhere.
        assert_eq!(read(&[full], &elsewhere).unwrap()[0].content, "mine");
        std::fs::remove_dir_all(&d).unwrap();
    }

    /// Without folders that are off, an agent's shell reads files just as a person's terminal does.
    #[test]
    fn with_no_folder_off_an_agents_shell_reads_as_a_person_does() {
        let d = temp();
        std::fs::write(d.join("2026-10-20.log"), "log").unwrap();
        let none = crate::config::Config::default();
        let missing = read_outside(&["nope.txt".into()], &d, &none).unwrap_err().to_string();
        assert_eq!(missing, read(&["nope.txt".into()], &d).unwrap_err().to_string());
        // A link is sent under its own name.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(d.join("2026-10-20.log"), d.join("current.log")).unwrap();
            let sent = read_outside(&["current.log".into()], &d, &none).unwrap();
            assert_eq!((sent[0].name.as_str(), sent[0].content.as_str()), ("current.log", "log"));
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn saving_never_overwrites_and_keeps_every_file() {
        let d = temp();
        let dir = d.join("inbox").join("01FOLDER");
        // NFC and NFD é, and ß/ss: one name to a file system that folds them (macOS's does the first), two elsewhere.
        let files =
            check(vec![file("caf\u{e9}.md", "nfc"), file("cafe\u{301}.md", "nfd"), file("notes.md", "n")]).unwrap();
        let saved = save(&dir, &files).unwrap();
        let names: Vec<&str> = saved.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names.len(), 3);
        let on_disk: usize = std::fs::read_dir(&dir).unwrap().count();
        assert_eq!(on_disk, 3, "{names:?}");
        for (f, text) in saved.iter().zip(["nfc", "nfd", "n"]) {
            assert_eq!(std::fs::read_to_string(dir.join(&f.name)).unwrap(), text);
        }
        // A file already there under a name gets the next one, as a folding file system would make happen.
        std::fs::write(dir.join("x.md"), "first").unwrap();
        assert_eq!(save_one(&dir, &file("x.md", "second")).unwrap(), "x-2.md");
        assert_eq!(std::fs::read_to_string(dir.join("x.md")).unwrap(), "first");
        // An existing folder is never written into or removed, and errors name no paths.
        let e = save(&dir, &files).unwrap_err().to_string();
        assert!(!e.contains(&*d.display().to_string()), "{e}");
        assert_eq!(std::fs::read_to_string(dir.join("x.md")).unwrap(), "first");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // An inbox folder left open is closed up again.
            let other = d.join("inbox").join("01OTHER");
            std::fs::set_permissions(d.join("inbox"), std::fs::Permissions::from_mode(0o755)).unwrap();
            save(&other, &files).unwrap();
            assert_eq!(std::fs::metadata(d.join("inbox")).unwrap().permissions().mode() & 0o777, 0o700);
        }
        #[cfg(target_os = "macos")]
        {
            use std::os::unix::ffi::OsStrExt;
            let p = std::ffi::CString::new(dir.join("notes.md").as_os_str().as_bytes()).unwrap();
            let mut buf = [0u8; 64];
            // SAFETY: NUL-terminated names and a buffer of the length passed.
            let n = unsafe {
                libc::getxattr(p.as_ptr(), c"com.apple.quarantine".as_ptr(), buf.as_mut_ptr().cast(), buf.len(), 0, 0)
            };
            assert!(n > 0 && buf[..n as usize].starts_with(b"0081;"), "no quarantine mark");
        }
        std::fs::remove_dir_all(&d).unwrap();
    }

    #[test]
    fn the_quota_holds_per_sender_and_in_all() {
        let mut q = Quota::default();
        let t = Instant::now();
        let mb = 1 << 20;
        assert!(q.admit("bob", 0, 15 * mb, 0, 0, t).is_ok());
        let e = q.admit("bob", 0, 6 * mb, 15 * mb, 15 * mb, t).unwrap_err();
        assert!(e.contains("20 MB of files an hour from bob"), "{e}");
        // Another teammate has their own hour; an hour later bob has his again.
        assert!(q.admit("alice", 0, 6 * mb, 15 * mb, 0, t).is_ok());
        assert!(q.admit("bob", 0, 6 * mb, 21 * mb, 15 * mb, t + Duration::from_secs(3601)).is_ok());
        let e = q.admit("carol", 0, mb, QUOTA_TOTAL, 0, t).unwrap_err();
        assert!(e.contains("100 MB of teammates' files at most"), "{e}");
        // Nor does one teammate keep more than 25 MB of it, however slowly sent.
        let e = q.admit("bob", 0, 5 * mb, 21 * mb, 21 * mb, t + Duration::from_secs(7300)).unwrap_err();
        assert!(e.contains("25 MB of files from bob at most"), "{e}");
        assert!(q.admit("dave", 0, 5 * mb, 21 * mb, 0, t + Duration::from_secs(7300)).is_ok());
        // A message's text counts toward its sender's hour, and is taken however many files wait to be read here.
        assert!(q.admit("erin", 15 * mb, 5 * mb, 0, 0, t).is_ok());
        assert!(q.admit("erin", 1, 0, 0, 0, t).unwrap_err().contains("20 MB an hour from erin"));
        assert!(q.admit("frank", mb, 0, QUOTA_TOTAL, QUOTA_SENDER_KEPT, t).is_ok());
    }

    #[test]
    fn inlined_files_keep_their_fences_and_fit_or_dont() {
        let files = vec![file("a.md", "```rust\nfn x() {}\n```\n"), file("b.txt", "plain")];
        let out = inline("see these", &files, "bob/api", 64 * 1024).unwrap();
        assert!(out.starts_with("see these\n\n(bob/api runs an older Reason Network"), "{out}");
        assert!(out.contains("a.md:\n````\n```rust\nfn x() {}\n```\n````"), "{out}");
        assert!(out.ends_with("b.txt:\n```\nplain\n```"), "{out}");
        assert_eq!(inline("x", &[file("a", &"y".repeat(100))], "bob/api", 100), None);
    }
}
