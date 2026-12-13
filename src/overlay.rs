//! The review workspace (`gauntlet.agent.review = true`): agent changes go
//! to an overlay instead of your files, until you apply them.
//!
//! Each session has `<id>.overlay/{upper,work}` next to its saved JSON, in
//! gauntlet's data folder (outside the project, so the agent can't touch
//! it). Isolated bash mounts an overlayfs (lower = the project, upper = this
//! dir, `userxattr`) over the project path, so everything it writes lands in
//! `upper`. The file tools, which run in gauntlet itself, read and write
//! through the same view with `Overlay`. `/diff` lists the changes, `/apply`
//! copies them into the project, `/discard` drops them.
//!
//! In `upper`, a file shadows the project's, a character device 0/0 (a
//! "whiteout") means deleted, and a directory with the `user.overlay.opaque`
//! xattr replaces the project's directory instead of merging with it.

use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq)]
pub struct Overlay {
    /// The project.
    pub lower: PathBuf,
    pub upper: PathBuf,
    /// overlayfs scratch space (same filesystem as `upper`).
    pub work: PathBuf,
}

/// One pending change, by path relative to the project.
#[derive(Debug, Clone, PartialEq)]
pub enum Pending {
    Added(PathBuf),
    Modified(PathBuf),
    Deleted(PathBuf),
}

impl Pending {
    pub fn path(&self) -> &Path {
        match self {
            Pending::Added(p) | Pending::Modified(p) | Pending::Deleted(p) => p,
        }
    }
}

fn is_whiteout(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_char_device() && m.rdev() == 0)
}

#[cfg(target_os = "linux")]
fn is_opaque(dir: &Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let (Ok(path), Ok(name)) = (CString::new(dir.as_os_str().as_bytes()), CString::new("user.overlay.opaque")) else { return false };
    let mut value = [0u8; 4];
    let n = unsafe { libc::lgetxattr(path.as_ptr(), name.as_ptr(), value.as_mut_ptr().cast(), value.len()) };
    n > 0 && value[0] == b'y'
}

/// Only overlayfs (Linux) marks directories opaque.
#[cfg(not(target_os = "linux"))]
fn is_opaque(_dir: &Path) -> bool {
    false
}

/// Where a path of the merged view comes from.
enum Source {
    Upper(PathBuf),
    Lower(PathBuf),
    Gone,
}

impl Overlay {
    /// The overlay of the session whose JSON is `session_file`, created if needed.
    pub fn for_session(lower: &Path, session_file: &Path) -> std::io::Result<Overlay> {
        let base = session_file.with_extension("overlay");
        let (upper, work) = (base.join("upper"), base.join("work"));
        std::fs::create_dir_all(&upper)?;
        std::fs::create_dir_all(&work)?;
        Ok(Overlay { lower: lower.to_path_buf(), upper, work })
    }

    fn rel<'a>(&self, path: &'a Path) -> Option<&'a Path> {
        path.strip_prefix(&self.lower).ok()
    }

    /// Resolve a project path in the merged view.
    fn source(&self, path: &Path) -> Source {
        let Some(rel) = self.rel(path) else { return Source::Lower(path.to_path_buf()) };
        // Walk down: a whiteout or an opaque dir on the way decides.
        let mut upper = self.upper.clone();
        let mut hidden_below = false;
        for part in rel.components() {
            upper.push(part);
            if is_whiteout(&upper) {
                return Source::Gone;
            }
            if upper.is_dir() && is_opaque(&upper) {
                hidden_below = true;
            }
        }
        if std::fs::symlink_metadata(&upper).is_ok() {
            Source::Upper(upper)
        } else if hidden_below {
            Source::Gone
        } else {
            Source::Lower(path.to_path_buf())
        }
    }

    pub fn read(&self, path: &Path) -> std::io::Result<Vec<u8>> {
        match self.source(path) {
            Source::Upper(p) | Source::Lower(p) => std::fs::read(p),
            Source::Gone => Err(std::io::Error::new(std::io::ErrorKind::NotFound, "deleted (pending: /diff)")),
        }
    }

    pub fn is_dir(&self, path: &Path) -> bool {
        match self.source(path) {
            Source::Upper(p) | Source::Lower(p) => p.is_dir(),
            Source::Gone => false,
        }
    }

    #[cfg(test)]
    pub fn exists(&self, path: &Path) -> bool {
        match self.source(path) {
            Source::Upper(p) | Source::Lower(p) => p.exists(),
            Source::Gone => false,
        }
    }

    /// Write into `upper` (replacing a whiteout if the file was deleted).
    pub fn write(&self, path: &Path, bytes: &[u8]) -> std::io::Result<()> {
        let rel = self.rel(path).ok_or_else(|| std::io::Error::other("outside the project"))?;
        let target = self.upper.join(rel);
        if let Some(dir) = target.parent() {
            std::fs::create_dir_all(dir)?;
        }
        if is_whiteout(&target) {
            std::fs::remove_file(&target)?;
        }
        std::fs::write(target, bytes)
    }

    /// Drop `upper`'s version of a file, so the project's shows again
    /// (what `/undo` does to a file the agent created).
    pub fn forget(&self, path: &Path) -> std::io::Result<()> {
        let rel = self.rel(path).ok_or_else(|| std::io::Error::other("outside the project"))?;
        std::fs::remove_file(self.upper.join(rel))
    }

    /// A directory's entries in the merged view: (name, is_dir).
    pub fn list(&self, dir: &Path) -> std::io::Result<Vec<(String, bool)>> {
        let mut entries = std::collections::BTreeMap::new();
        let rel = self.rel(dir).map(Path::to_path_buf);
        let upper_dir = rel.as_ref().map(|r| self.upper.join(r));
        let opaque = upper_dir.as_deref().is_some_and(is_opaque);
        if !opaque && !matches!(self.source(dir), Source::Gone) {
            if let Ok(read) = std::fs::read_dir(dir) {
                for e in read.flatten() {
                    entries.insert(e.file_name().to_string_lossy().into_owned(), e.path().is_dir());
                }
            }
        }
        if let Some(upper_dir) = upper_dir.filter(|d| d.is_dir()) {
            for e in std::fs::read_dir(upper_dir)?.flatten() {
                let name = e.file_name().to_string_lossy().into_owned();
                if is_whiteout(&e.path()) {
                    entries.remove(&name);
                } else {
                    entries.insert(name, e.path().is_dir());
                }
            }
        }
        if entries.is_empty() && !self.is_dir(dir) {
            return Err(std::io::Error::new(std::io::ErrorKind::NotFound, "no such directory"));
        }
        Ok(entries.into_iter().collect())
    }

    /// Everything pending, sorted by path.
    pub fn changes(&self) -> Vec<Pending> {
        let mut out = Vec::new();
        self.walk(Path::new(""), &mut out);
        out.sort_by(|a, b| a.path().cmp(b.path()));
        out
    }

    fn walk(&self, rel: &Path, out: &mut Vec<Pending>) {
        let Ok(entries) = std::fs::read_dir(self.upper.join(rel)) else { return };
        for e in entries.flatten() {
            let rel = rel.join(e.file_name());
            let (upper, lower) = (e.path(), self.lower.join(&rel));
            let lower_exists = std::fs::symlink_metadata(&lower).is_ok();
            if is_whiteout(&upper) {
                if lower_exists {
                    out.push(Pending::Deleted(rel));
                }
            } else if upper.is_dir() && !upper.is_symlink() {
                if is_opaque(&upper) && lower.is_dir() {
                    // Everything the project has there that upper doesn't is deleted.
                    for l in std::fs::read_dir(&lower).into_iter().flatten().flatten() {
                        if std::fs::symlink_metadata(upper.join(l.file_name())).is_err() {
                            out.push(Pending::Deleted(rel.join(l.file_name())));
                        }
                    }
                }
                self.walk(&rel, out);
            } else if !lower_exists {
                out.push(Pending::Added(rel));
            } else if std::fs::read(&upper).ok() != std::fs::read(&lower).ok() {
                out.push(Pending::Modified(rel));
            } else {
                // Copied up but unchanged: nothing to apply, so drop it.
                let _ = std::fs::remove_file(&upper);
            }
        }
    }

    /// Copy pending changes (all, or those under `only`) into the project,
    /// then drop them from the overlay. Returns what was applied.
    pub fn apply(&self, only: Option<&Path>) -> Result<Vec<Pending>, String> {
        let chosen: Vec<Pending> = self.changes().into_iter().filter(|c| only.is_none_or(|o| c.path().starts_with(o))).collect();
        for change in &chosen {
            let (upper, lower) = (self.upper.join(change.path()), self.lower.join(change.path()));
            let shown = change.path().display();
            match change {
                Pending::Added(_) | Pending::Modified(_) => {
                    if let Some(dir) = lower.parent() {
                        std::fs::create_dir_all(dir).map_err(|e| format!("{shown}: {e}"))?;
                    }
                    if upper.is_symlink() {
                        let target = std::fs::read_link(&upper).map_err(|e| format!("{shown}: {e}"))?;
                        let _ = std::fs::remove_file(&lower);
                        std::os::unix::fs::symlink(target, &lower).map_err(|e| format!("{shown}: {e}"))?;
                    } else {
                        std::fs::copy(&upper, &lower).map_err(|e| format!("{shown}: {e}"))?;
                    }
                }
                Pending::Deleted(_) => {
                    let removed = if lower.is_dir() && !lower.is_symlink() { std::fs::remove_dir_all(&lower) } else { std::fs::remove_file(&lower) };
                    removed.map_err(|e| format!("{shown}: {e}"))?;
                }
            }
        }
        self.discard(only)?;
        Ok(chosen)
    }

    /// Drop pending changes (all, or those under `only`) without applying.
    pub fn discard(&self, only: Option<&Path>) -> Result<(), String> {
        let target = only.map_or(self.upper.clone(), |o| self.upper.join(o));
        if target == self.upper {
            for e in std::fs::read_dir(&self.upper).map_err(|e| e.to_string())?.flatten() {
                remove(&e.path())?;
            }
        } else if std::fs::symlink_metadata(&target).is_ok() {
            remove(&target)?;
        }
        Ok(())
    }

    /// The diff of one pending change, for `/diff`.
    pub fn diff(&self, change: &Pending) -> String {
        let read = |p: PathBuf| std::fs::read(p).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
        let (old, new) = match change {
            Pending::Added(p) => (String::new(), read(self.upper.join(p))),
            Pending::Modified(p) => (read(self.lower.join(p)), read(self.upper.join(p))),
            Pending::Deleted(p) => (read(self.lower.join(p)), String::new()),
        };
        if old.contains('\0') || new.contains('\0') {
            return "  (binary)".into();
        }
        crate::agent::diff(&old, &new)
            .iter()
            .map(|d| match d {
                crate::agent::DiffLine::Context(n, l) => format!("  {n:>5}   {l}"),
                crate::agent::DiffLine::Removed(n, l) => format!("  {n:>5} - {l}"),
                crate::agent::DiffLine::Added(n, l) => format!("  {n:>5} + {l}"),
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn remove(path: &Path) -> Result<(), String> {
    let result = if path.is_dir() && !path.is_symlink() { std::fs::remove_dir_all(path) } else { std::fs::remove_file(path) };
    result.map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A project and an overlay for it (upper written by hand here; the
    /// sandbox tests check that overlayfs writes the same format).
    fn setup(name: &str) -> Overlay {
        let base = std::env::temp_dir().join(format!("gauntlet-overlay-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let lower = base.join("project");
        std::fs::create_dir_all(lower.join("src")).unwrap();
        std::fs::write(lower.join("README"), "hello\n").unwrap();
        std::fs::write(lower.join("src/a.rs"), "fn a() {}\n").unwrap();
        std::fs::write(lower.join("old.txt"), "old\n").unwrap();
        Overlay::for_session(&lower, &base.join("session.json")).unwrap()
    }

    #[test]
    fn file_tools_read_and_write_through_the_overlay() {
        let o = setup("rw");
        let readme = o.lower.join("README");
        o.write(&readme, b"changed\n").unwrap();
        assert_eq!(o.read(&readme).unwrap(), b"changed\n");
        assert_eq!(std::fs::read(&readme).unwrap(), b"hello\n", "the project is untouched");
        o.write(&o.lower.join("src/new.rs"), b"fn n() {}\n").unwrap();
        let names: Vec<String> = o.list(&o.lower.join("src")).unwrap().into_iter().map(|(n, _)| n).collect();
        assert_eq!(names, ["a.rs", "new.rs"]);
        assert_eq!(o.changes(), [Pending::Modified("README".into()), Pending::Added("src/new.rs".into())]);
        assert!(o.diff(&o.changes()[0]).contains("- hello") && o.diff(&o.changes()[0]).contains("+ changed"));
        o.forget(&o.lower.join("src/new.rs")).unwrap();
        assert!(!o.exists(&o.lower.join("src/new.rs")));
    }

    #[test]
    fn apply_and_discard_work_by_path() {
        let o = setup("apply");
        o.write(&o.lower.join("README"), b"applied\n").unwrap();
        o.write(&o.lower.join("src/a.rs"), b"discarded\n").unwrap();
        let applied = o.apply(Some(Path::new("README"))).unwrap();
        assert_eq!(applied, [Pending::Modified("README".into())]);
        assert_eq!(std::fs::read(o.lower.join("README")).unwrap(), b"applied\n");
        assert_eq!(o.changes(), [Pending::Modified("src/a.rs".into())]);
        o.discard(None).unwrap();
        assert!(o.changes().is_empty());
        assert_eq!(std::fs::read(o.lower.join("src/a.rs")).unwrap(), b"fn a() {}\n");
    }
}
