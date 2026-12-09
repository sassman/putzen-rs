use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use dua_core::{Entry, Options, Order, Walk};
use putzen_cli::{FileToFolderMatch, Folder, IsFolderToRemove};

type HiddenFilter = dyn Fn(&OsStr) -> bool + Send + Sync;

enum Visit {
    Skip,
    Descend,
    Match(Folder),
}

/// Single decision point shared by the pruning predicate (worker threads) and
/// the consumer, so a directory is never pruned and reported inconsistently.
fn classify(entry: &Entry, allows_hidden: &HiddenFilter, rules: &[FileToFolderMatch]) -> Visit {
    if entry.depth == 0 {
        return Visit::Descend;
    }
    // byte-level check: works for non-UTF-8 names too, and `.` is always ASCII
    let is_hidden = entry.file_name.as_encoded_bytes().first() == Some(&b'.');
    if is_hidden && !allows_hidden(&entry.file_name) {
        return Visit::Skip;
    }
    // A symlink to a directory counts as a directory regardless of `--follow`
    // (jwalk's `path().is_dir()` did too), so a symlink named `target` still
    // matches a rule. `--follow` only decides in `FolderWalk::next` whether the
    // link is also walked into; this function never reads it.
    let path = entry.path();
    if !(entry.file_type.is_dir() || entry.file_type.is_symlink() && path.is_dir()) {
        return Visit::Skip;
    }
    match Folder::try_from(path) {
        Ok(folder) if rules.iter().any(|r| r.is_folder_to_remove(&folder)) => Visit::Match(folder),
        _ => Visit::Descend,
    }
}

/// Yields every folder matching a cleanup rule, without descending into it.
///
/// dua-core never follows symlinks, so `--follow` is emulated: each symlinked
/// directory becomes an additional walk root, deduplicated by canonical path
/// to survive link cycles.
pub struct FolderWalk {
    follow: bool,
    allows_hidden: Arc<HiddenFilter>,
    rules: &'static [FileToFolderMatch],
    roots: Vec<PathBuf>,
    visited_roots: HashSet<PathBuf>,
    yielded: HashSet<PathBuf>,
    walk: Option<Walk>,
}

impl FolderWalk {
    pub fn new(
        root: &Path,
        follow: bool,
        allows_hidden: impl Fn(&OsStr) -> bool + Send + Sync + 'static,
        rules: &'static [FileToFolderMatch],
    ) -> Self {
        Self {
            follow,
            allows_hidden: Arc::new(allows_hidden),
            rules,
            roots: vec![root.to_path_buf()],
            visited_roots: HashSet::from([root.to_path_buf()]),
            yielded: HashSet::new(),
            walk: None,
        }
    }

    fn start(&self, root: &Path) -> Walk {
        let allows_hidden = Arc::clone(&self.allows_hidden);
        let rules = self.rules;
        dua_core::walk(
            root,
            8,
            Order::ParentFirst,
            Options::default().skip_metadata(),
            move |entry| matches!(classify(entry, &*allows_hidden, rules), Visit::Descend),
        )
    }
}

impl Iterator for FolderWalk {
    type Item = Folder;

    fn next(&mut self) -> Option<Folder> {
        loop {
            let Some(walk) = self.walk.as_mut() else {
                let root = self.roots.pop()?;
                self.walk = Some(self.start(&root));
                continue;
            };
            let Some(entry) = walk.next() else {
                self.walk = None;
                continue;
            };
            let Ok(entry) = entry else { continue };
            match classify(&entry, &*self.allows_hidden, self.rules) {
                Visit::Match(folder) => {
                    if self.yielded.insert(folder.as_ref().to_path_buf()) {
                        return Some(folder);
                    }
                }
                Visit::Descend if self.follow && entry.file_type.is_symlink() => {
                    if let Ok(target) = entry.path().canonicalize() {
                        if self.visited_roots.insert(target.clone()) {
                            self.roots.push(target);
                        }
                    }
                }
                _ => {}
            }
        }
    }
}
