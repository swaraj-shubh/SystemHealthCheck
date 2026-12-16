//! Storage manager backend: native directory analysis (size per child, largest
//! files, usage by file type) and the list of safe cleanup targets.
//!
//! Analysis never follows symlinks and never leaves the starting filesystem.
//! Native deletion is only ever applied to the fixed directories returned by
//! [`targets`]; system-wide cleanup goes through allowlisted registry commands.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

const TOP_FILES: usize = 25;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Video,
    Audio,
    Images,
    Documents,
    Archives,
    DiskImages,
    Code,
    Other,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::Video => "Video",
            Kind::Audio => "Audio",
            Kind::Images => "Images",
            Kind::Documents => "Documents",
            Kind::Archives => "Archives",
            Kind::DiskImages => "Disk images / ISOs",
            Kind::Code => "Code & text",
            Kind::Other => "Other",
        }
    }
}

pub fn classify(path: &Path) -> Kind {
    let ext = path.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "mp4" | "mkv" | "avi" | "mov" | "webm" | "flv" | "wmv" | "m4v" => Kind::Video,
        "mp3" | "flac" | "wav" | "ogg" | "m4a" | "opus" | "aac" => Kind::Audio,
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "svg" | "bmp" | "tif" | "tiff" | "heic" | "raw" => Kind::Images,
        "pdf" | "doc" | "docx" | "odt" | "xls" | "xlsx" | "ods" | "ppt" | "pptx" | "odp" | "epub" => Kind::Documents,
        "zip" | "tar" | "gz" | "xz" | "bz2" | "zst" | "7z" | "rar" | "tgz" | "deb" | "rpm" => Kind::Archives,
        "iso" | "img" | "qcow2" | "vdi" | "vmdk" | "vhd" | "ova" => Kind::DiskImages,
        "rs" | "py" | "js" | "ts" | "c" | "h" | "cpp" | "java" | "go" | "sh" | "txt" | "md" | "json" | "xml" | "html" | "css" | "log" => Kind::Code,
        _ => Kind::Other,
    }
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub path: PathBuf,
    pub size: u64,
    pub is_dir: bool,
}

#[derive(Debug, Clone, Default)]
pub struct Analysis {
    pub root: PathBuf,
    pub total: u64,
    pub files: u64,
    /// Direct children, largest first.
    pub children: Vec<Entry>,
    /// Largest files anywhere below `root`, largest first.
    pub top_files: Vec<Entry>,
    pub kinds: BTreeMap<Kind, u64>,
    /// Some entries could not be read (permissions).
    pub unreadable: u64,
    pub cancelled: bool,
}

/// Disk space actually used (allocated blocks), like `du`.
fn on_disk(m: &std::fs::Metadata) -> u64 {
    m.blocks() * 512
}

struct Walk<'a> {
    dev: u64,
    cancel: &'a AtomicBool,
    top: BinaryHeap<Reverse<(u64, PathBuf)>>,
    kinds: BTreeMap<Kind, u64>,
    files: u64,
    unreadable: u64,
}

impl Walk<'_> {
    fn file(&mut self, path: PathBuf, size: u64) {
        self.files += 1;
        *self.kinds.entry(classify(&path)).or_default() += size;
        if self.top.len() < TOP_FILES {
            self.top.push(Reverse((size, path)));
        } else if self.top.peek().is_some_and(|Reverse((min, _))| size > *min) {
            self.top.pop();
            self.top.push(Reverse((size, path)));
        }
    }

    /// Total size of `path` (a file or a directory tree).
    fn size_of(&mut self, path: &Path) -> u64 {
        let mut total = 0;
        let mut stack = vec![path.to_path_buf()];
        while let Some(p) = stack.pop() {
            if self.cancel.load(Ordering::Relaxed) {
                break;
            }
            let Ok(m) = std::fs::symlink_metadata(&p) else {
                self.unreadable += 1;
                continue;
            };
            if m.file_type().is_symlink() || (m.is_dir() && m.dev() != self.dev) {
                continue;
            }
            if m.is_dir() {
                total += on_disk(&m);
                match std::fs::read_dir(&p) {
                    Ok(rd) => stack.extend(rd.flatten().map(|e| e.path())),
                    Err(_) => self.unreadable += 1,
                }
            } else {
                let s = on_disk(&m);
                total += s;
                self.file(p, s);
            }
        }
        total
    }
}

/// Analyze `root`: size of every direct child plus tree-wide statistics.
pub fn analyze(root: &Path, cancel: &AtomicBool) -> Analysis {
    let mut a = Analysis { root: root.to_path_buf(), ..Default::default() };
    let Ok(rm) = std::fs::metadata(root) else {
        a.unreadable = 1;
        return a;
    };
    let mut w = Walk { dev: rm.dev(), cancel, top: BinaryHeap::new(), kinds: BTreeMap::new(), files: 0, unreadable: 0 };
    match std::fs::read_dir(root) {
        Ok(rd) => {
            for e in rd.flatten() {
                let path = e.path();
                let is_dir = std::fs::symlink_metadata(&path).is_ok_and(|m| m.is_dir());
                let size = w.size_of(&path);
                a.total += size;
                a.children.push(Entry { path, size, is_dir });
            }
        }
        Err(_) => w.unreadable += 1,
    }
    a.children.sort_by(|x, y| y.size.cmp(&x.size));
    a.top_files = w.top.into_sorted_vec().into_iter().map(|Reverse((size, path))| Entry { path, size, is_dir: false }).collect();
    a.top_files.sort_by(|x, y| y.size.cmp(&x.size));
    a.kinds = w.kinds;
    a.files = w.files;
    a.unreadable = w.unreadable;
    a.cancelled = cancel.load(Ordering::Relaxed);
    a
}

/// A place where space can be reclaimed.
#[derive(Debug, Clone)]
pub struct Target {
    pub id: &'static str,
    pub name: &'static str,
    pub description: &'static str,
    /// Directories whose *contents* are removed natively (user-owned data).
    pub dirs: Vec<PathBuf>,
    /// Allowlisted registry command that cleans this (needs administrator rights).
    pub registry_id: Option<&'static str>,
    /// Directories measured to show how much space is used.
    pub measure: Vec<PathBuf>,
}

pub fn targets() -> Vec<Target> {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let have_home = home.components().count() >= 3; // refuse "/" or "/root"-less odd values
    let mut t = Vec::new();
    if have_home {
        let trash = home.join(".local/share/Trash");
        t.push(Target {
            id: "trash",
            name: "Trash",
            description: "Files you deleted from the file manager.",
            dirs: vec![trash.join("files"), trash.join("info")],
            registry_id: None,
            measure: vec![trash.join("files")],
        });
        let cache = home.join(".cache");
        t.push(Target {
            id: "user-cache",
            name: "User cache (~/.cache)",
            description: "Thumbnails and application caches. Apps rebuild them as needed.",
            dirs: vec![cache.clone()],
            registry_id: None,
            measure: vec![cache],
        });
    }
    t.push(Target {
        id: "apt-cache",
        name: "APT package cache",
        description: "Downloaded .deb files in /var/cache/apt/archives (apt-get clean).",
        dirs: vec![],
        registry_id: Some("apt-clean"),
        measure: vec![PathBuf::from("/var/cache/apt/archives")],
    });
    t.push(Target {
        id: "journal",
        name: "System journal logs",
        description: "Keeps the newest 100 MiB of journald logs (journalctl --vacuum-size).",
        dirs: vec![],
        registry_id: Some("journal-vacuum"),
        measure: vec![PathBuf::from("/var/log/journal")],
    });
    t
}

/// Size of a target (sum of its measured directories).
pub fn target_size(t: &Target) -> u64 {
    let never = AtomicBool::new(false);
    t.measure.iter().map(|p| analyze(p, &never).total).sum()
}

/// Delete everything inside `dir` (not `dir` itself); returns bytes freed.
/// Symlinks are removed, never followed. Only call with a path from [`targets`].
pub fn clean_contents(dir: &Path) -> u64 {
    // Defence in depth: never act on shallow paths such as "/" or "/home".
    if !dir.is_absolute() || dir.components().count() < 4 {
        return 0;
    }
    let never = AtomicBool::new(false);
    let mut freed = 0;
    let Ok(rd) = std::fs::read_dir(dir) else { return 0 };
    for e in rd.flatten() {
        let p = e.path();
        let size = analyze_one(&p, &never);
        let ok = match std::fs::symlink_metadata(&p) {
            Ok(m) if m.is_dir() => std::fs::remove_dir_all(&p).is_ok(),
            Ok(_) => std::fs::remove_file(&p).is_ok(),
            Err(_) => false,
        };
        if ok {
            freed += size;
        }
    }
    freed
}

fn analyze_one(p: &Path, cancel: &AtomicBool) -> u64 {
    let dev = std::fs::symlink_metadata(p).map(|m| m.dev()).unwrap_or(0);
    Walk { dev, cancel, top: BinaryHeap::new(), kinds: BTreeMap::new(), files: 0, unreadable: 0 }.size_of(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("shc-sm-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn analyze_and_clean() {
        let root = tmp("a");
        std::fs::create_dir_all(root.join("big/inner")).unwrap();
        std::fs::write(root.join("big/inner/movie.mp4"), vec![1u8; 200_000]).unwrap();
        std::fs::write(root.join("small.txt"), b"hi").unwrap();
        std::os::unix::fs::symlink("/usr", root.join("link")).unwrap();
        let a = analyze(&root, &AtomicBool::new(false));
        assert_eq!(a.children[0].path, root.join("big"));
        assert!(a.children[0].is_dir && a.children[0].size >= 200_000);
        assert_eq!(a.top_files[0].path, root.join("big/inner/movie.mp4"));
        assert!(a.kinds[&Kind::Video] >= 200_000);
        assert_eq!(a.files, 2, "symlink must not be followed");
        // clean_contents refuses shallow paths and clears deep ones.
        assert_eq!(clean_contents(Path::new("/tmp")), 0);
        let freed = clean_contents(&root.join("big"));
        assert!(freed >= 200_000 && std::fs::read_dir(root.join("big")).unwrap().count() == 0);
        assert!(root.join("link").exists(), "link target untouched");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn classify_kinds() {
        assert_eq!(classify(Path::new("a.ISO")), Kind::DiskImages);
        assert_eq!(classify(Path::new("noext")), Kind::Other);
    }
}
