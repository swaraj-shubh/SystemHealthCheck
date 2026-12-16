//! Storage manager backend: native directory analysis (size per child, largest
//! files, usage by file type) and the list of safe cleanup targets.
//!
//! Analysis never follows symlinks and never leaves the starting filesystem.
//! Native deletion is only ever applied to the fixed directories returned by
//! [`targets`]; system-wide cleanup goes through allowlisted registry commands.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap};
use std::ffi::{OsStr, OsString};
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
    /// Unix time of the scan these numbers come from.
    pub scanned_at: i64,
}

/// Disk space actually used (allocated blocks), like `du`.
fn on_disk(m: &std::fs::Metadata) -> u64 {
    m.blocks() * 512
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NodeKind {
    Dir,
    File,
    /// Symlink, other filesystem or unreadable: listed, never counted or entered.
    Skipped,
}

#[derive(Debug)]
struct Node {
    name: OsString,
    /// Own blocks plus everything below.
    size: u64,
    kind: NodeKind,
    unreadable: bool,
    children: Vec<Node>,
}

fn walk(path: &Path, name: OsString, dev: u64, cancel: &AtomicBool) -> Node {
    let mut n = Node { name, size: 0, kind: NodeKind::Skipped, unreadable: false, children: Vec::new() };
    if cancel.load(Ordering::Relaxed) {
        return n;
    }
    let Ok(m) = std::fs::symlink_metadata(path) else {
        n.unreadable = true;
        return n;
    };
    if m.file_type().is_symlink() || (m.is_dir() && m.dev() != dev) {
        return n;
    }
    n.size = on_disk(&m);
    if !m.is_dir() {
        n.kind = NodeKind::File;
        return n;
    }
    n.kind = NodeKind::Dir;
    read_children(&mut n, path, dev, cancel);
    n
}

fn read_children(n: &mut Node, path: &Path, dev: u64, cancel: &AtomicBool) {
    let Ok(rd) = std::fs::read_dir(path) else {
        n.unreadable = true;
        return;
    };
    for e in rd.flatten() {
        let c = walk(&e.path(), e.file_name(), dev, cancel);
        n.size += c.size;
        n.children.push(c);
    }
}

/// One finished scan, kept in memory so that browsing below its root needs no
/// further disk access.
// ponytail: holds a node per file, so memory grows with the file count; store
// only directories plus their largest files if that ever gets too big.
#[derive(Debug)]
pub struct Tree {
    root: PathBuf,
    node: Node,
    scanned_at: i64,
    cancelled: bool,
}

#[derive(Default)]
struct Summary {
    files: u64,
    unreadable: u64,
    kinds: BTreeMap<Kind, u64>,
    top: BinaryHeap<Reverse<(u64, PathBuf)>>,
}

impl Summary {
    /// `path` is the location of `n`; it is reused as a buffer while descending.
    fn add(&mut self, n: &Node, path: &mut PathBuf) {
        self.unreadable += u64::from(n.unreadable);
        if n.kind == NodeKind::File {
            self.files += 1;
            *self.kinds.entry(classify(Path::new(&n.name))).or_default() += n.size;
            if self.top.len() < TOP_FILES || self.top.peek().is_some_and(|Reverse((min, _))| n.size > *min) {
                self.top.push(Reverse((n.size, path.clone())));
                if self.top.len() > TOP_FILES {
                    self.top.pop();
                }
            }
        }
        for c in &n.children {
            path.push(&c.name);
            self.add(c, path);
            path.pop();
        }
    }
}

/// Remove the node at `rel` below `n`; returns the bytes it held.
fn remove_node(n: &mut Node, rel: &[&OsStr]) -> Option<u64> {
    let (first, rest) = rel.split_first()?;
    let i = n.children.iter().position(|c| c.name == *first)?;
    let freed = if rest.is_empty() { n.children.remove(i).size } else { remove_node(&mut n.children[i], rest)? };
    n.size -= freed;
    Some(freed)
}

impl Tree {
    pub fn scan(root: &Path, cancel: &AtomicBool) -> Tree {
        let mut node = Node { name: OsString::new(), size: 0, kind: NodeKind::Dir, unreadable: false, children: Vec::new() };
        match std::fs::metadata(root) {
            Ok(m) => read_children(&mut node, root, m.dev(), cancel),
            Err(_) => node.unreadable = true,
        }
        Tree { root: root.to_path_buf(), node, scanned_at: crate::util::now(), cancelled: cancel.load(Ordering::Relaxed) }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Statistics for `dir`, or `None` if this scan does not cover it.
    pub fn analysis(&self, dir: &Path) -> Option<Analysis> {
        let mut node = &self.node;
        for part in dir.strip_prefix(&self.root).ok()?.components() {
            node = node.children.iter().find(|c| c.name == part.as_os_str())?;
        }
        if node.kind != NodeKind::Dir {
            return None;
        }
        let mut sum = Summary::default();
        sum.add(node, &mut dir.to_path_buf());
        let mut a = Analysis {
            root: dir.to_path_buf(),
            total: node.children.iter().map(|c| c.size).sum(),
            files: sum.files,
            children: node.children.iter().map(|c| Entry { path: dir.join(&c.name), size: c.size, is_dir: c.kind == NodeKind::Dir }).collect(),
            top_files: sum.top.into_sorted_vec().into_iter().map(|Reverse((size, path))| Entry { path, size, is_dir: false }).collect(),
            kinds: sum.kinds,
            unreadable: sum.unreadable,
            cancelled: self.cancelled,
            scanned_at: self.scanned_at,
        };
        a.children.sort_by(|x, y| y.size.cmp(&x.size));
        Some(a)
    }

    /// Forget a file or folder that no longer exists (e.g. moved to Trash).
    pub fn remove(&mut self, path: &Path) {
        if let Ok(rel) = path.strip_prefix(&self.root) {
            let parts: Vec<&OsStr> = rel.components().map(|c| c.as_os_str()).collect();
            remove_node(&mut self.node, &parts);
        }
    }
}

/// Analyze `root`: size of every direct child plus tree-wide statistics.
pub fn analyze(root: &Path, cancel: &AtomicBool) -> Analysis {
    Tree::scan(root, cancel).analysis(root).unwrap_or_default()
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
        let dev = std::fs::symlink_metadata(&p).map(|m| m.dev()).unwrap_or(0);
        let size = walk(&p, OsString::new(), dev, &never).size;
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

/// Browser-style back/forward history of visited folders.
#[derive(Debug, Default)]
pub struct History {
    back: Vec<PathBuf>,
    forward: Vec<PathBuf>,
}

impl History {
    /// Record leaving `from` for a new folder; drops the forward trail.
    pub fn visit(&mut self, from: PathBuf) {
        self.back.push(from);
        self.forward.clear();
    }
    pub fn back(&mut self, current: PathBuf) -> Option<PathBuf> {
        let p = self.back.pop()?;
        self.forward.push(current);
        Some(p)
    }
    pub fn forward(&mut self, current: PathBuf) -> Option<PathBuf> {
        let p = self.forward.pop()?;
        self.back.push(current);
        Some(p)
    }
    pub fn can_back(&self) -> bool {
        !self.back.is_empty()
    }
    pub fn can_forward(&self) -> bool {
        !self.forward.is_empty()
    }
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
    fn history_back_forward() {
        let mut h = History::default();
        h.visit("/a".into()); // at /b
        assert_eq!(h.back("/b".into()), Some("/a".into()));
        assert_eq!(h.forward("/a".into()), Some("/b".into()));
        assert!(h.can_back() && !h.can_forward());
        h.back("/b".into());
        h.visit("/a".into()); // a new destination forgets /b
        assert_eq!(h.forward("/c".into()), None);
    }

    #[test]
    fn cached_tree_drills_down_and_forgets() {
        let root = tmp("t");
        std::fs::create_dir_all(root.join("d/e")).unwrap();
        std::fs::write(root.join("d/e/f.bin"), vec![1u8; 100_000]).unwrap();
        let mut t = Tree::scan(&root, &AtomicBool::new(false));
        std::fs::remove_dir_all(&root).unwrap(); // prove nothing below touches disk
        let before = t.analysis(&root).unwrap().total;
        let sub = t.analysis(&root.join("d/e")).unwrap();
        assert_eq!(sub.top_files[0].path, root.join("d/e/f.bin"));
        assert!(t.analysis(&root.join("nope")).is_none() && t.analysis(Path::new("/usr")).is_none());
        t.remove(&root.join("d/e/f.bin"));
        let after = t.analysis(&root).unwrap();
        assert!(before - after.total >= 100_000 && after.files == 0);
    }

    #[test]
    fn classify_kinds() {
        assert_eq!(classify(Path::new("a.ISO")), Kind::DiskImages);
        assert_eq!(classify(Path::new("noext")), Kind::Other);
    }
}
