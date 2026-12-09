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
    // The starting directory is exempt from the hidden filter, but not from
    // the rules: `putzen <project>/target` must clean `target`.
    // byte-level check: works for non-UTF-8 names too, and `.` is always ASCII
    let is_hidden = entry.file_name.as_encoded_bytes().first() == Some(&b'.');
    if entry.depth > 0 && is_hidden && !allows_hidden(&entry.file_name) {
        return Visit::Skip;
    }
    // A symlink to a directory counts as a directory regardless of `--follow`
    // (jwalk's `path().is_dir()` did too), so a link to a directory that
    // matches a rule is reported. `--follow` only decides in `FolderWalk::next`
    // whether the link is also walked into; this function never reads it.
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
/// directory becomes an additional walk root. A root is skipped when an
/// earlier walk already reached it, which also breaks link cycles.
pub struct FolderWalk {
    follow: bool,
    allows_hidden: Arc<HiddenFilter>,
    rules: &'static [FileToFolderMatch],
    roots: Vec<PathBuf>,
    /// Directories reached by a walk; only tracked with `follow`.
    covered: HashSet<PathBuf>,
    queued: HashSet<PathBuf>,
    yielded: HashSet<PathBuf>,
    walk: Option<Walk>,
    #[cfg(test)]
    walks_started: usize,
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
            covered: HashSet::new(),
            queued: HashSet::new(),
            yielded: HashSet::new(),
            walk: None,
            #[cfg(test)]
            walks_started: 0,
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
                if self.covered.contains(&root) {
                    continue;
                }
                #[cfg(test)]
                {
                    self.walks_started += 1;
                }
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
                Visit::Descend if self.follow && entry.file_type.is_dir() => {
                    self.covered.insert(entry.path());
                }
                Visit::Descend if self.follow && entry.file_type.is_symlink() => {
                    if let Ok(target) = entry.path().canonicalize() {
                        if !self.covered.contains(&target) && self.queued.insert(target.clone()) {
                            self.roots.push(target);
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static NO_RULES: [FileToFolderMatch; 0] = [];

    fn walks_started(root: &Path) -> usize {
        let mut walk = FolderWalk::new(root, true, |_| false, &NO_RULES);
        while walk.next().is_some() {}
        walk.walks_started
    }

    #[cfg(unix)]
    #[test]
    fn nested_self_links_start_a_single_walk() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let mut dir = root.clone();
        for i in 0..20 {
            std::os::unix::fs::symlink(&dir, dir.join("self")).unwrap();
            dir = dir.join(format!("d{i}"));
            std::fs::create_dir(&dir).unwrap();
        }
        assert_eq!(walks_started(&root), 1);
    }

    #[cfg(unix)]
    #[test]
    fn link_into_the_walked_tree_is_not_walked_again() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("a/deep")).unwrap();
        // sibling order is unspecified, so the link may be seen before its target
        std::os::unix::fs::symlink(root.join("a/deep"), root.join("0-link")).unwrap();
        std::os::unix::fs::symlink(root.join("a/deep"), root.join("z-link")).unwrap();
        assert_eq!(walks_started(&root), 1);
    }

    #[cfg(unix)]
    #[test]
    fn link_to_an_unseen_directory_is_walked_once() {
        let outside = tempfile::TempDir::new().unwrap();
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("a")).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("b")).unwrap();
        assert_eq!(walks_started(&root), 2);
    }
}
