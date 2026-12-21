//! Files passing between a controller and the session's user, such as a conversation's
//! attachments one way and what an agent made the other. Each is in one folder per conversation
//! under `root`, and a file that is there is never replaced, so what the user or an agent changed
//! in it stays. Names are checked here, not trusted: one a Windows path could read another way is
//! refused, never renamed. A file is placed or taken only through plain folders, never a link or
//! junction, and only a regular file is taken.
use crate::{RpcError, RpcResult, invalid};
use serde_json::json;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// The largest file placed or taken, as the code runner takes.
pub const MAX_BYTES: u64 = 32 * 1024 * 1024;
/// Longest full path, in UTF-16 units: Windows' MAX_PATH less its terminator, so apps that
/// don't take long paths, such as Office, still open it.
const MAX_PATH: usize = 259;
const RESERVED: [&str; 4] = ["CON", "PRN", "AUX", "NUL"];
const RESERVED_DEVICES: [&str; 2] = ["COM", "LPT"];
/// Characters Windows forbids in a name; `misleading` has those that make a name show as something
/// it is not.
const FORBIDDEN: &[char] = &['<', '>', ':', '"', '/', '\\', '|', '?', '*'];

static NEXT: AtomicU64 = AtomicU64::new(0);

pub struct Files {
    root: PathBuf,
}

impl Files {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    /// Places `data` as `name` in `folder`, unless a file of that name is there already.
    /// Returns its full path and whether it was written.
    pub fn put(&self, folder: &str, name: &str, data: &[u8]) -> RpcResult {
        let path = self.path(folder, name)?;
        if data.len() as u64 > MAX_BYTES {
            return Err(invalid("A file must be at most 32 MiB."));
        }
        let directory = self.directory(folder, true).map_err(failed)?;
        let written = place(&directory, &path, data).map_err(failed)?;
        Ok(json!({"path": path.to_string_lossy(), "written": written}))
    }

    /// Makes `folder` if it is missing, so the user can save in it before anything is placed.
    /// Returns its full path.
    pub fn folder(&self, folder: &str) -> RpcResult {
        checked_folder(folder)?;
        let path = self.directory(folder, true).map_err(|error| {
            RpcError::unsent(
                "folder_not_made",
                &format!("The folder was not made: {error}."),
            )
        })?;
        Ok(json!({"path": path.to_string_lossy()}))
    }

    /// The bytes of `name` in `folder`: a regular file of at most MAX_BYTES.
    pub fn get(&self, folder: &str, name: &str) -> Result<Vec<u8>, RpcError> {
        let path = self.path(folder, name)?;
        let missing = || {
            RpcError::unsent(
                "file_not_found",
                &format!("There is no {name} in the folder."),
            )
        };
        let refused = |error: io::Error| match error.kind() {
            io::ErrorKind::NotFound => missing(),
            _ => RpcError::unsent(
                "file_not_taken",
                &format!("The file was not taken: {error}."),
            ),
        };
        self.directory(folder, false).map_err(refused)?;
        let file = open_unfollowed(&path).map_err(refused)?;
        let found = file.metadata().map_err(refused)?;
        if !plain_file(&found) {
            return Err(RpcError::unsent(
                "file_not_taken",
                &format!("{name} is not a regular file: a link, a folder or another kind of file."),
            ));
        }
        let too_big = || invalid(&format!("{name} is over 32 MiB."));
        if found.len() > MAX_BYTES {
            return Err(too_big());
        }
        let mut data = Vec::new();
        file.take(MAX_BYTES + 1)
            .read_to_end(&mut data)
            .map_err(refused)?;
        if data.len() as u64 > MAX_BYTES {
            return Err(too_big()); // it grew while read
        }
        Ok(data)
    }

    /// The conversation's folder, checked plain from the root down; made if missing when `make`.
    fn directory(&self, folder: &str, make: bool) -> io::Result<PathBuf> {
        let path = self.root.join(folder);
        for each in [&self.root, &path] {
            plain_directory(each, make)?;
        }
        Ok(path)
    }

    fn path(&self, folder: &str, name: &str) -> Result<PathBuf, RpcError> {
        checked_folder(folder)?;
        checked_name(name)?;
        let path = self.root.join(folder).join(name);
        if path.to_string_lossy().encode_utf16().count() > MAX_PATH {
            return Err(invalid("The file's name is too long for its folder."));
        }
        Ok(path)
    }
}

/// A conversation's folder: letters, digits, `-` and `_`, up to 64.
pub fn checked_folder(folder: &str) -> Result<(), RpcError> {
    let fits = (1..=64).contains(&folder.len())
        && folder
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if fits {
        Ok(())
    } else {
        Err(invalid("A folder is 1 to 64 letters, digits, - or _."))
    }
}

/// A single file name Windows reads one way only.
pub fn checked_name(name: &str) -> Result<(), RpcError> {
    let refuse = |why: &str| Err(invalid(&format!("The file name is refused: {why}.")));
    if name.is_empty() || name == "." || name == ".." {
        return refuse("it names no file");
    }
    if name
        .chars()
        .any(|c| FORBIDDEN.contains(&c) || (c as u32) < 0x20)
    {
        return refuse("it holds a character Windows forbids in a name, such as : / \\ or *");
    }
    if name.chars().any(misleading) {
        return refuse("it holds an invisible or direction character");
    }
    // Windows drops a trailing dot or space, so the name would differ from the one checked.
    if name.ends_with('.') || name.ends_with(' ') {
        return refuse("it ends with a dot or a space");
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    let device = RESERVED_DEVICES.iter().any(|prefix| {
        stem.strip_prefix(prefix)
            .is_some_and(|rest| rest.chars().count() == 1 && "0123456789¹²³".contains(rest))
    });
    if RESERVED.contains(&stem.as_str()) || device || stem == "CONIN$" || stem == "CONOUT$" {
        return refuse("Windows reserves it for a device");
    }
    Ok(())
}

/// Invisible, direction and line-breaking characters.
fn misleading(c: char) -> bool {
    matches!(
        c as u32,
        0x00AD | 0x061C | 0x200B..=0x200F | 0x2028..=0x202E | 0x2060..=0x2069 | 0xFEFF
    )
}

/// Checks `path` is a directory, made if missing when `make`; refuses one that is a link or
/// junction, which could lead elsewhere.
fn plain_directory(path: &Path, make: bool) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Err(error) if make && error.kind() == io::ErrorKind::NotFound => fs::create_dir_all(path),
        Err(error) => Err(error),
        Ok(found) if found.is_dir() && !found.file_type().is_symlink() => Ok(()),
        Ok(_) => Err(io::Error::other(format!(
            "{} is not a plain folder",
            path.display()
        ))),
    }
}

/// Opens a file to read without following it if it is a link or junction: Windows opens the
/// reparse point itself, which `plain_file` then refuses. Elsewhere, where only the tests run, a
/// link is refused first.
fn open_unfollowed(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[cfg(not(windows))]
    if fs::symlink_metadata(path)?.file_type().is_symlink() {
        return Err(io::Error::other(format!("{} is a link", path.display())));
    }
    options.open(path)
}

/// A regular file, and no reparse point of any kind.
fn plain_file(found: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if found.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return false;
        }
    }
    found.is_file()
}

/// Writes a temporary file, then links it under its name: the name appears whole or not at
/// all, and a name already there is left as it is. Returns whether it was placed.
fn place(directory: &Path, path: &Path, data: &[u8]) -> io::Result<bool> {
    let temporary = directory.join(format!(
        ".placing-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::SeqCst)
    ));
    let written = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        match fs::hard_link(&temporary, path) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(error) => Err(error),
        }
    })();
    let _ = fs::remove_file(&temporary);
    written
}

/// Nothing was placed: the name appears only once its link is made, the last step.
fn failed(error: io::Error) -> RpcError {
    RpcError::unsent(
        "file_not_placed",
        &format!("The file was not placed: {error}."),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files() -> Files {
        let root = std::env::temp_dir().join(format!(
            "windows-tools-files-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        Files::new(root.join("files"))
    }

    #[test]
    fn a_file_is_placed_once_and_never_replaced() {
        let files = files();
        let placed = files.put("t1", "report.xlsx", b"first").unwrap();
        assert_eq!(placed["written"], true);
        let path = PathBuf::from(placed["path"].as_str().unwrap());
        assert!(path.ends_with(Path::new("t1").join("report.xlsx")));
        assert_eq!(
            files.put("t1", "report.xlsx", b"second").unwrap()["written"],
            false
        );
        assert_eq!(fs::read(&path).unwrap(), b"first");
        assert!(!files.root.join("t2").exists()); // each conversation has its own folder
        let left: Vec<_> = fs::read_dir(path.parent().unwrap()).unwrap().collect();
        assert_eq!(left.len(), 1); // no temporary file stays
    }

    #[test]
    fn names_windows_could_read_another_way_are_refused() {
        for name in [
            "",
            ".",
            "..",
            "a/b.txt",
            "a\\b.txt",
            "C:x.txt",
            "a.txt:stream",
            "a?.txt",
            "a\u{7}b",
            "report.",
            "report ",
            "CON",
            "con.txt",
            "Nul.tar.gz",
            "COM1",
            "lpt9.log",
            "COM¹",
            "CONIN$",
            "a\u{202E}fdp.exe",
            "a\u{200B}b.txt",
            "soft\u{00AD}hyphen.txt",
            "line\u{2028}break.txt",
        ] {
            assert!(checked_name(name).is_err(), "{name:?} was let in");
        }
        for name in [
            "report.xlsx",
            "報價單.pdf",
            "COM10.txt",
            "console.log",
            "a b.txt",
            "..hidden",
        ] {
            assert!(checked_name(name).is_ok(), "{name:?} was refused");
        }
        for folder in ["", "../x", "a/b", "a.b", &"x".repeat(65)] {
            assert!(checked_folder(folder).is_err(), "{folder:?} was let in");
        }
        assert!(checked_folder("01a286f1a7a977a0a9bf773fe4a4c81e").is_ok());
        let files = files();
        let long = format!("{}.txt", "x".repeat(255));
        assert_eq!(
            files.put("t1", &long, b"x").unwrap_err().code,
            "invalid_arguments"
        );
    }

    #[test]
    fn a_file_over_the_limit_is_refused_before_anything_is_written() {
        let files = files();
        let big = vec![0u8; MAX_BYTES as usize + 1];
        assert!(files.put("t1", "big.bin", &big).is_err());
        assert!(!files.root.exists());
    }

    #[test]
    fn a_file_comes_back_whole_from_a_folder_made_first() {
        let files = files();
        let made = files.folder("t1").unwrap();
        assert!(PathBuf::from(made["path"].as_str().unwrap()).ends_with("t1"));
        assert_eq!(files.folder("t1").unwrap(), made); // made once, then found
        fs::write(files.root.join("t1").join("報價單.xlsx"), "長頸鹿").unwrap();
        assert_eq!(files.get("t1", "報價單.xlsx").unwrap(), "長頸鹿".as_bytes());
        assert_eq!(
            files.get("t1", "missing.txt").unwrap_err().code,
            "file_not_found"
        );
        assert_eq!(
            files.get("t2", "報價單.xlsx").unwrap_err().code,
            "file_not_found"
        );
        assert!(!files.root.join("t2").exists()); // taking makes no folder
        assert_eq!(
            files.get("t1", "CON").unwrap_err().code,
            "invalid_arguments"
        );
        assert_eq!(files.folder("../x").unwrap_err().code, "invalid_arguments");
        fs::create_dir(files.root.join("t1").join("inner")).unwrap();
        assert_eq!(files.get("t1", "inner").unwrap_err().code, "file_not_taken");
    }

    #[test]
    fn a_file_over_the_limit_is_not_taken() {
        let files = files();
        files.folder("t1").unwrap();
        let big = File::create(files.root.join("t1").join("big.bin")).unwrap();
        big.set_len(MAX_BYTES + 1).unwrap(); // sparse
        assert_eq!(
            files.get("t1", "big.bin").unwrap_err().code,
            "invalid_arguments"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_file_that_is_a_link_is_not_taken() {
        let files = files();
        files.folder("t1").unwrap();
        let secret = files.root.with_file_name("secret");
        fs::write(&secret, "secret").unwrap();
        std::os::unix::fs::symlink(&secret, files.root.join("t1").join("a.txt")).unwrap();
        assert_eq!(files.get("t1", "a.txt").unwrap_err().code, "file_not_taken");
        let elsewhere = files.root.with_file_name("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        fs::write(elsewhere.join("b.txt"), "b").unwrap();
        std::os::unix::fs::symlink(&elsewhere, files.root.join("t2")).unwrap();
        assert_eq!(files.get("t2", "b.txt").unwrap_err().code, "file_not_taken");
        assert_eq!(files.folder("t2").unwrap_err().code, "folder_not_made");
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_that_is_a_link_is_refused() {
        let files = files();
        let elsewhere = files.root.with_file_name("elsewhere");
        fs::create_dir_all(&elsewhere).unwrap();
        fs::create_dir_all(&files.root).unwrap();
        std::os::unix::fs::symlink(&elsewhere, files.root.join("t1")).unwrap();
        let refused = files.put("t1", "a.txt", b"x").unwrap_err();
        assert_eq!(refused.code, "file_not_placed");
        assert!(!elsewhere.join("a.txt").exists());
    }
}
