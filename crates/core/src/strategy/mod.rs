use crate::Error;
use crate::filter::CopyFilter;
use crate::{CopyMode, CopyReport, InitProgress, Result};
use std::fs;
use std::path::Path;

#[cfg(target_os = "macos")]
mod apfs;
#[cfg(target_os = "linux")]
mod btrfs;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
mod reflink;

pub(crate) trait Strategy {
    fn copy_directory(
        &self,
        from: &Path,
        to: &Path,
        mode: CopyMode,
        filter: &CopyFilter,
    ) -> Result<CopyReport>;

    fn initialize_directory(
        &self,
        _path: &Path,
        _progress: &mut dyn FnMut(InitProgress),
    ) -> Result<StrategyInit> {
        Ok(StrategyInit::AlreadyNative)
    }

    fn remove_directory(&self, path: &Path) -> Result<()> {
        fs::remove_dir_all(path)?;
        Ok(())
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum StrategyInit {
    AlreadyNative,
    Converted,
}

pub(crate) fn default_strategy() -> Box<dyn Strategy> {
    #[cfg(target_os = "linux")]
    return Box::new(linux::LinuxStrategy);

    #[cfg(target_os = "macos")]
    return Box::new(apfs::ApfsStrategy);

    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    return Box::new(UnsupportedStrategy);
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
struct UnsupportedStrategy;

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
impl Strategy for UnsupportedStrategy {
    fn copy_directory(
        &self,
        _from: &Path,
        _to: &Path,
        _mode: CopyMode,
        _filter: &CopyFilter,
    ) -> Result<CopyReport> {
        Err(Error::CowUnavailable(
            "no copy-on-write strategy has been implemented for this platform".into(),
        ))
    }
}

#[cfg(all(test, unix))]
fn copy_symlink(from: &Path, to: &Path) -> Result<()> {
    std::os::unix::fs::symlink(fs::read_link(from)?, to)?;
    Ok(())
}

#[cfg(all(test, windows))]
fn copy_symlink(from: &Path, to: &Path) -> Result<()> {
    let target = fs::read_link(from)?;
    if fs::metadata(from)?.is_dir() {
        std::os::windows::fs::symlink_dir(target, to)?;
        return Ok(());
    }
    std::os::windows::fs::symlink_file(target, to)?;
    Ok(())
}

#[cfg(test)]
pub(crate) struct TestStrategy;

#[cfg(test)]
impl Strategy for TestStrategy {
    fn copy_directory(
        &self,
        from: &Path,
        to: &Path,
        mode: CopyMode,
        filter: &CopyFilter,
    ) -> Result<CopyReport> {
        fs::create_dir(to)?;
        for entry in walkdir::WalkDir::new(from)
            .min_depth(1)
            .follow_links(false)
            .into_iter()
            .filter_entry(|entry| mode == CopyMode::All || !filter.excludes_entry(from, entry))
        {
            let entry = entry?;
            let destination = to.join(
                entry
                    .path()
                    .strip_prefix(from)
                    .map_err(|error| Error::Path(error.to_string()))?,
            );
            if entry.file_type().is_dir() {
                fs::create_dir(&destination)?;
                continue;
            }
            if entry.file_type().is_symlink() {
                copy_symlink(entry.path(), &destination)?;
                continue;
            }
            fs::copy(entry.path(), destination)?;
        }
        Ok(CopyReport::default())
    }
}

#[cfg(test)]
pub(crate) struct FailureStrategy;

#[cfg(test)]
impl Strategy for FailureStrategy {
    fn copy_directory(
        &self,
        _from: &Path,
        _to: &Path,
        _mode: CopyMode,
        _filter: &CopyFilter,
    ) -> Result<CopyReport> {
        Err(Error::CowUnavailable("test failure".into()))
    }
}

/// How a copy meets the system's refusal to give an entry's copy its source's owner, or a
/// protected extended attribute, and a special file it cannot copy (a socket, a FIFO, a device):
/// `fail` (converting a workspace in place, where the copy replaces the source and must be it in
/// every way), or `note` (a rift, which the account that makes it may own, and which leaves a
/// special file out).
#[cfg(unix)]
pub(crate) struct Refusals {
    keep_going: bool,
    pub(crate) report: CopyReport,
}

#[cfg(unix)]
impl Refusals {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn fail() -> Self {
        Self {
            keep_going: false,
            report: CopyReport::default(),
        }
    }

    pub(crate) fn note() -> Self {
        Self {
            keep_going: true,
            report: CopyReport::default(),
        }
    }

    // EPERM is the system's refusal; anything else is a failure of the copy
    fn noted(&self, error: &std::io::Error) -> bool {
        self.keep_going && error.raw_os_error() == Some(libc::EPERM)
    }

    /// Whether a refusal to set a copy's owner was noted, the copy keeping the copying account.
    pub(crate) fn owner(&mut self, error: &std::io::Error) -> bool {
        let noted = self.noted(error);
        if noted {
            self.report.owners_not_kept += 1;
        }
        noted
    }

    /// Leaves a special file (a socket, a FIFO, a device) out of a rift, counted. A conversion,
    /// which replaces the source, fails on one, naming it.
    pub(crate) fn special_file(&mut self, source: &Path) -> Result<()> {
        if !self.keep_going {
            return Err(Error::UnsupportedEntry(source.to_path_buf()));
        }
        self.report.special_files_left_out += 1;
        Ok(())
    }

    /// Whether the system's refusal to let this account read an entry (EACCES or EPERM: a file it
    /// may not open, a folder it may not list or enter) was noted, the entry left out of the rift
    /// and named by `relative`, its path from the copy's source. A conversion, which replaces the
    /// source, notes none: the caller fails on the error.
    pub(crate) fn unreadable(&mut self, error: &std::io::Error, relative: &Path) -> bool {
        let noted =
            self.keep_going && matches!(error.raw_os_error(), Some(libc::EACCES | libc::EPERM));
        if noted {
            self.report.unreadable_left_out.push(relative.to_path_buf());
        }
        noted
    }

    /// Whether a refusal to set an extended attribute on a copy was noted, the copy going without.
    pub(crate) fn attribute(&mut self, error: &std::io::Error) -> bool {
        let noted = self.noted(error);
        if noted {
            self.report.attributes_not_kept += 1;
        }
        noted
    }
}

/// Gives a copy (`to`) its source's owner and group. Where the system refuses them (an entry
/// another account owns, or a group this account is not in) and `refusals` notes it, the copy
/// stays the copying account's own and keeps the source's group where the account may give it,
/// as `cp -p` does.
#[cfg(unix)]
pub(crate) fn copy_owner(
    to: &std::ffi::CStr,
    metadata: &fs::Metadata,
    from: &Path,
    refusals: &mut Refusals,
) -> Result<()> {
    use std::os::unix::fs::MetadataExt;

    // SAFETY: `to` is a valid null-terminated path, and uid/gid come from filesystem metadata.
    if unsafe { libc::lchown(to.as_ptr(), metadata.uid(), metadata.gid()) } == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    // SAFETY: `geteuid` reads the process's effective user id and cannot fail.
    let owner_is_ours = metadata.uid() == unsafe { libc::geteuid() };
    if !refusals.owner(&error) {
        // the group alone is what was refused only where the owner was already this account's
        let refused = if owner_is_ours && error.raw_os_error() == Some(libc::EPERM) {
            "copying the group of"
        } else {
            "copying the owner of"
        };
        return Err(at(refused, from)(error));
    }
    // the owner was the one refused: the group still goes on where this account may give it
    if owner_is_ours {
        return Ok(());
    }
    // SAFETY: as above; an owner of `uid_t::MAX` (-1) leaves the owner as it is.
    if unsafe { libc::lchown(to.as_ptr(), libc::uid_t::MAX, metadata.gid()) } != 0 {
        let error = std::io::Error::last_os_error();
        // a group this account is not in: the copy keeps the one it was made with
        if error.raw_os_error() != Some(libc::EPERM) {
            return Err(at("copying the group of", from)(error));
        }
    }
    Ok(())
}

/// Names a failed file operation by what it was doing and the source entry it was copying.
#[cfg(unix)]
/// Whether this account may list a folder and enter it, as the system judges it (modes and access
/// lists alike): a folder whose listing works but whose entries cannot be reached (mode 644) is
/// refused here, before its copy is made.
#[cfg(unix)]
pub(crate) fn readable_directory(path: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidInput, error))?;
    // SAFETY: `name` is a null-terminated C string that lives for the call.
    if unsafe { libc::access(name.as_ptr(), libc::R_OK | libc::X_OK) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

pub(crate) fn at(operation: &'static str, path: &Path) -> impl Fn(std::io::Error) -> Error {
    move |source| Error::Fs {
        operation,
        path: path.to_path_buf(),
        source,
    }
}

#[cfg(all(test, unix))]
mod refusal_tests {
    use super::*;
    use tempfile::TempDir;

    // What the system answers this account for giving `path` another account's owner (root's),
    // or nothing when the account is root, which may give any owner.
    fn owner_refused(path: &Path) -> Option<std::io::Error> {
        use std::os::unix::ffi::OsStrExt;

        // SAFETY: `geteuid` reads the process's effective user id and cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            return None;
        }
        let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `path` is a valid C string; a group of `gid_t::MAX` (-1) leaves the group.
        let result = unsafe { libc::lchown(path.as_ptr(), 0, libc::gid_t::MAX) };
        assert_ne!(result, 0, "an account that is not root gave root a file");
        Some(std::io::Error::last_os_error())
    }

    #[test]
    fn a_rift_notes_an_owner_the_system_refuses_and_a_conversion_fails_on_it() {
        let temp = TempDir::new().unwrap();
        let file = temp.path().join("file");
        fs::write(&file, "kept").unwrap();
        let Some(refused) = owner_refused(&file) else {
            eprintln!("skipped: running as root, which may give any owner");
            return;
        };

        let mut rift = Refusals::note();
        assert!(rift.owner(&refused));
        assert_eq!(rift.report.owners_not_kept, 1);
        assert_eq!(rift.report.attributes_not_kept, 0);

        let mut conversion = Refusals::fail();
        assert!(!conversion.owner(&refused));
        assert_eq!(conversion.report, CopyReport::default());
    }

    #[test]
    fn a_rift_leaves_out_a_special_file_and_a_conversion_fails_naming_it() {
        let socket = Path::new("/w/nested/.git/fsmonitor--daemon.ipc");

        let mut rift = Refusals::note();
        rift.special_file(socket).unwrap();
        assert_eq!(rift.report.special_files_left_out, 1);

        let error = Refusals::fail().special_file(socket).unwrap_err();
        assert!(matches!(&error, Error::UnsupportedEntry(path) if path == socket));
    }

    #[test]
    fn a_rift_names_what_it_may_not_read_and_a_conversion_does_not() {
        let refused = std::io::Error::from_raw_os_error(libc::EACCES);
        let protected = std::io::Error::from_raw_os_error(libc::EPERM);

        let mut rift = Refusals::note();
        assert!(rift.unreadable(&refused, Path::new("secret.key")));
        assert!(rift.unreadable(&protected, Path::new("Documents")));
        for other in [libc::EIO, libc::ENOSPC, libc::ENOENT] {
            assert!(!rift.unreadable(
                &std::io::Error::from_raw_os_error(other),
                Path::new("other")
            ));
        }
        assert_eq!(
            rift.report.unreadable_left_out,
            [
                std::path::PathBuf::from("secret.key"),
                std::path::PathBuf::from("Documents")
            ]
        );

        assert!(!Refusals::fail().unreadable(&refused, Path::new("secret.key")));
    }

    #[test]
    fn only_the_system_s_refusal_is_noted() {
        let mut rift = Refusals::note();
        for other in [libc::EACCES, libc::ENOSPC, libc::EIO] {
            let error = std::io::Error::from_raw_os_error(other);
            assert!(!rift.owner(&error));
            assert!(!rift.attribute(&error));
        }
        assert!(rift.attribute(&std::io::Error::from_raw_os_error(libc::EPERM)));
        assert_eq!(
            rift.report,
            CopyReport {
                owners_not_kept: 0,
                attributes_not_kept: 1,
                special_files_left_out: 0,
                unreadable_left_out: Vec::new(),
            }
        );
    }

    #[test]
    fn a_file_error_names_what_it_was_doing_and_the_entry() {
        let error = at("copying the owner of", Path::new("/home/a/.viminfo"))(
            std::io::Error::from_raw_os_error(libc::EPERM),
        );
        assert!(matches!(
            &error,
            Error::Fs { operation: "copying the owner of", path, .. } if path == Path::new("/home/a/.viminfo")
        ));
        assert_eq!(
            error.to_string(),
            format!(
                "copying the owner of /home/a/.viminfo: {}",
                std::io::Error::from_raw_os_error(libc::EPERM)
            )
        );
    }
}
