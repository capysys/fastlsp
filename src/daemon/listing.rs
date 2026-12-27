//! The files in a watched directory. When a directory is moved away, no platform tells what was in
//! it, so that has to be known before.

use std::collections::{BTreeMap, HashMap};
use std::ffi::OsStr;
use std::ops::Bound;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Entry {
    File,
    /// Link to a directory. What is in there is not known.
    Link,
    /// File or directory that nobody wants to hear of, including everything below it.
    Ignored,
}

/// What a path was that is gone.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Gone {
    /// The files that were below it. None if it was a file itself.
    Known(Vec<PathBuf>),
    Ignored,
    /// There may have been anything below it.
    Unknown,
}

#[derive(Debug, Default)]
struct Contents {
    entries: HashMap<Box<OsStr>, Entry>,
    /// All of them are known, as opposed to those that happened to be reported.
    is_listed: bool,
}

/// Names without links to directories, by directory.
#[derive(Debug, Default)]
pub(crate) struct Listing {
    dirs: BTreeMap<PathBuf, Contents>,
    len: usize,
}

impl Listing {
    /// Number of files and directories.
    pub fn len(&self) -> usize {
        self.len + self.dirs.len()
    }

    pub fn add(&mut self, path: &Path, entry: Entry) {
        if let (Some(dir), Some(name)) = (path.parent(), path.file_name()) {
            let contents = self.dirs.entry(dir.to_path_buf()).or_default();
            let known = contents.entries.insert(name.into(), entry);
            self.len += usize::from(known.is_none());
        }
    }

    pub fn add_dir(&mut self, path: &Path) {
        self.take_entry(path);
        self.dirs.entry(path.to_path_buf()).or_default();
    }

    /// Adds something that was gone before anybody could see what it was: a file or a directory.
    /// `is_complete` if a directory had nothing in it but what is reported. What is known of it
    /// already remains true.
    pub fn add_unseen(&mut self, path: &Path, is_complete: bool) {
        let entry = match self.take_entry(path) {
            Some(Entry::Link) => Entry::Link,
            _ => Entry::File,
        };
        self.add(path, entry);
        self.add_unseen_dir(path, is_complete);
    }

    /// Like [`Self::add_unseen`], but it does not matter if it was a file.
    pub fn add_unseen_dir(&mut self, path: &Path, is_complete: bool) {
        let contents = self.dirs.entry(path.to_path_buf());
        let contents = contents.or_insert_with(|| Contents {
            is_listed: true,
            ..Contents::default()
        });
        contents.is_listed &= is_complete;
    }

    /// Records that every entry of the directory was added.
    pub fn mark_listed(&mut self, dir: &Path) {
        self.dirs.entry(dir.to_path_buf()).or_default().is_listed = true;
    }

    /// Forgets what is in a directory that turned out to be of no concern.
    pub fn ignore(&mut self, dir: &Path) {
        self.remove(dir);
        self.add(dir, Entry::Ignored);
    }

    /// Forgets `path` and everything below it.
    pub fn remove(&mut self, path: &Path) -> Gone {
        let entry = self.take_entry(path);
        let below: Vec<PathBuf> = self
            .dirs
            .range::<Path, _>((Bound::Included(path), Bound::Unbounded))
            .map(|(dir, _)| dir)
            .take_while(|dir| dir.starts_with(path))
            .cloned()
            .collect();
        if below.is_empty() {
            return match entry {
                Some(Entry::File | Entry::Ignored) => Gone::Known(Vec::new()),
                None if self.is_in_ignored(path) => Gone::Ignored,
                Some(Entry::Link) | None => Gone::Unknown,
            };
        }
        let mut files = Vec::new();
        // What is behind a link is not known, whatever else was reported of the path.
        let mut is_known = entry != Some(Entry::Link);
        for dir in below {
            let contents = self.dirs.remove(&dir).unwrap_or_default();
            self.len -= contents.entries.len();
            is_known &= contents.is_listed;
            for (name, entry) in contents.entries {
                match entry {
                    Entry::File => files.push(dir.join(&*name)),
                    Entry::Link => is_known = false,
                    Entry::Ignored => {}
                }
            }
        }
        if is_known {
            Gone::Known(files)
        } else {
            Gone::Unknown
        }
    }

    /// Like [`Self::remove`] for what is known not to have been a directory.
    pub fn remove_file(&mut self, path: &Path) -> Gone {
        let is_link = self.entry(path) == Some(Entry::Link);
        match self.remove(path) {
            Gone::Unknown if !is_link => Gone::Known(Vec::new()),
            gone => gone,
        }
    }

    fn entry(&self, path: &Path) -> Option<Entry> {
        let contents = self.dirs.get(path.parent()?)?;
        contents.entries.get(path.file_name()?).copied()
    }

    fn take_entry(&mut self, path: &Path) -> Option<Entry> {
        let contents = self.dirs.get_mut(path.parent()?)?;
        let entry = contents.entries.remove(path.file_name()?)?;
        self.len -= 1;
        Some(entry)
    }

    pub fn is_in_ignored(&self, path: &Path) -> bool {
        let mut dirs = path.ancestors().skip(1);
        dirs.any(|dir| self.entry(dir) == Some(Entry::Ignored))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listing(dirs: &[&str], entries: &[(&str, Entry)]) -> Listing {
        let mut listing = Listing::default();
        for dir in dirs {
            listing.add_dir(Path::new(dir));
            listing.mark_listed(Path::new(dir));
        }
        for (path, entry) in entries {
            listing.add(Path::new(path), *entry);
        }
        listing
    }

    #[test]
    fn directories_that_are_gone_name_the_files_left_in_them() {
        let mut listing = listing(
            &["r", "r/lib", "r/lib/deep", "r/lib.v1"],
            &[
                ("r/lib/a.py", Entry::File),
                ("r/lib/b.py", Entry::File),
                ("r/lib/deep/c.py", Entry::File),
                ("r/lib.v1/d.py", Entry::File),
            ],
        );
        let gone = |listing: &mut Listing, path: &str| listing.remove(Path::new(path));
        assert_eq!(gone(&mut listing, "r/lib/b.py"), Gone::Known(Vec::new()));
        let files = ["r/lib/a.py", "r/lib/deep/c.py"].map(PathBuf::from);
        assert_eq!(gone(&mut listing, "r/lib"), Gone::Known(files.into()));
        assert_eq!(gone(&mut listing, "r/lib"), Gone::Unknown);
        assert_eq!(listing.len(), 3);
        listing.remove(Path::new("r"));
        assert_eq!(listing.len(), 0);
    }

    #[test]
    fn what_was_never_listed_is_unknown() {
        let mut listing = listing(
            &["r", "r/linked", "r/partial"],
            &[
                ("r/linked/lib", Entry::Link),
                ("r/link", Entry::Link),
                ("r/feature", Entry::Ignored),
            ],
        );
        listing.add_dir(Path::new("r/partial/unread"));
        for path in ["r/linked", "r/link", "r/partial", "r/anything"] {
            assert_eq!(listing.remove(Path::new(path)), Gone::Unknown, "{path}");
        }
        let nested = Path::new("r/feature/src/a.py");
        assert_eq!(listing.remove(nested), Gone::Ignored);
        // It may be used for something else later.
        listing.add_dir(Path::new("r/feature"));
        assert_eq!(listing.remove(nested), Gone::Unknown);
    }

    #[test]
    fn links_that_were_also_reported_unseen_are_unknown() {
        let link = Path::new("r/link");
        let mut replaced = listing(&["r"], &[("r/link", Entry::Link)]);
        replaced.add_unseen(link, true);
        assert_eq!(replaced.remove(link), Gone::Unknown, "link, then unseen");

        let mut recreated = listing(&["r"], &[]);
        recreated.add_unseen(link, true);
        recreated.add(link, Entry::Link);
        assert_eq!(recreated.remove(link), Gone::Unknown, "unseen, then link");
        assert_eq!(recreated.len(), 1);

        let mut unlinked = listing(&["r"], &[("r/link", Entry::Link)]);
        assert_eq!(unlinked.remove_file(link), Gone::Unknown, "no directory");
        assert_eq!(unlinked.remove_file(link), Gone::Known(Vec::new()));
    }
}
