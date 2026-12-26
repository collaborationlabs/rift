use super::{Refusals, Step, Strategy, at, copy_owner, may, readable_directory, readable_walk};
use crate::{
    CopyMode, CopyReport, Error, Result,
    filter::{CopyFilter, GitEntries},
};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

pub(super) struct ApfsStrategy;

impl Strategy for ApfsStrategy {
    fn copy_directory(
        &self,
        from: &Path,
        to: &Path,
        mode: CopyMode,
        filter: &CopyFilter,
    ) -> Result<CopyReport> {
        match mode {
            // the whole tree in one clone: what it cannot give the copy, it leaves as the caller's
            CopyMode::All => match clone_path_apfs(from, to, Cloned::Workspace) {
                Ok(()) => Ok(CopyReport::default()),
                // One call cannot leave out what this account may not read: the walk does, with
                // a filter that drops nothing, so an exact copy names what it left out as a
                // filtered one does.
                Err(Error::Fs { source, .. })
                    if matches!(source.raw_os_error(), Some(libc::EACCES | libc::EPERM)) =>
                {
                    if to.exists() {
                        fs::remove_dir_all(to).map_err(at("removing the partial copy", to))?;
                    }
                    let mut refusals = Refusals::note();
                    let everything = CopyFilter::new(&[], &[], GitEntries::ALL, false)?;
                    clone_filtered_directory_apfs(from, to, &everything, &mut refusals)?;
                    Ok(refusals.report)
                }
                Err(error) => Err(error),
            },
            CopyMode::Filtered => {
                let mut refusals = Refusals::note();
                clone_filtered_directory_apfs(from, to, filter, &mut refusals)?;
                Ok(refusals.report)
            }
        }
    }
}

fn clone_filtered_directory_apfs(
    from: &Path,
    to: &Path,
    filter: &CopyFilter,
    refusals: &mut Refusals,
) -> Result<()> {
    fs::create_dir(to).map_err(at("making the folder", to))?;
    let copied = copy_entries_apfs(from, to, filter, refusals);
    if copied.is_err() {
        make_removable(to);
    }
    copied
}

fn copy_entries_apfs(
    from: &Path,
    to: &Path,
    filter: &CopyFilter,
    refusals: &mut Refusals,
) -> Result<()> {
    use std::collections::HashMap;
    use std::os::unix::fs::MetadataExt;

    let mut hard_links = HashMap::new();
    let mut directories: Vec<(PathBuf, PathBuf)> = Vec::new();
    let made = fs::symlink_metadata(to).map_err(at("reading", to))?;
    let plain = plain_folders(from, to, &made, filter)?;
    let mut walk = readable_walk(from, Some(filter));
    while let Some(step) = walk.next(refusals) {
        let (entry, relative, metadata) = match step? {
            Step::Entry {
                entry,
                relative,
                metadata,
            } => (entry, relative, metadata),
            Step::FolderRefused(relative) => {
                let _ = fs::remove_dir(to.join(&relative));
                directories.retain(|(source, _)| *source != from.join(&relative));
                continue;
            }
        };
        let source = entry.path();
        let destination = to.join(&relative);
        let file_type = metadata.file_type();
        if file_type.is_dir() {
            if plain.contains(source)
                && clone_plain_folder(source, &destination, &relative, &made, filter)?
            {
                walk.skip_current_dir();
                continue;
            }
            fs::create_dir(&destination).map_err(at("making the folder for", source))?;
            directories.push((source.to_path_buf(), destination));
        } else if file_type.is_file() {
            let key = (metadata.dev(), metadata.ino());
            // A further link shares the inode whose metadata the first one already copied.
            if let Some(existing) = hard_links.get(&key) {
                fs::hard_link(existing, &destination).map_err(at("linking the copy of", source))?;
                continue;
            }
            // `clonefile` does not say whether the source or the destination refused it: the
            // entry is left out only when the source itself may not be opened for reading
            match clone_path_apfs(source, &destination, Cloned::Entry) {
                Ok(()) => {}
                Err(error @ Error::Fs { .. }) => match fs::File::open(source) {
                    Err(cause) if refusals.unreadable(&cause, &relative) => continue,
                    _ => return Err(error),
                },
                Err(error) => return Err(error),
            }
            if metadata.nlink() > 1 {
                hard_links.insert(key, destination.clone());
            }
            copy_metadata_apfs(source, &destination, MetadataTarget::ClonedFile, refusals)?;
        } else if file_type.is_symlink() {
            let target = fs::read_link(source).map_err(at("reading the link", source))?;
            std::os::unix::fs::symlink(target, &destination)
                .map_err(at("copying the link", source))?;
            copy_metadata_apfs(source, &destination, MetadataTarget::Symlink, refusals)?;
        } else {
            refusals.special_file(source)?;
        }
    }
    for (source, destination) in directories.into_iter().rev() {
        copy_metadata_apfs(&source, &destination, MetadataTarget::Directory, refusals)?;
    }
    copy_metadata_apfs(from, to, MetadataTarget::Directory, refusals)?;
    Ok(())
}

/// The folders under `from` that one `clonefile` copies into `to` (made, and empty) as the walk
/// would: nothing in them, at any depth, is left out by the filter, may not be read, or is copied
/// otherwise by a call on the folder than by one on the entry ([`copied_alike`]).
///
/// The source can still change between this look and the clone: [`clone_plain_folder`] looks again.
fn plain_folders(
    from: &Path,
    to: &Path,
    made: &fs::Metadata,
    filter: &CopyFilter,
) -> Result<HashSet<PathBuf>> {
    // Of an access list that what is made in a folder inherits, a clone gives its top alone its part.
    if has_access_list(to)? {
        return Ok(HashSet::new());
    }
    let mut plain = HashSet::new();
    let mut walk = walkdir::WalkDir::new(from).min_depth(1).into_iter();
    while let Some(entry) = walk.next() {
        let apart = match &entry {
            Err(error) => match error.path() {
                Some(path) => path,
                None => return Ok(HashSet::new()),
            },
            Ok(entry) => {
                let is_dir = entry.file_type().is_dir();
                let excluded = filter.excludes_entry(from, entry);
                if excluded && is_dir {
                    walk.skip_current_dir();
                }
                let alike = !excluded
                    && entry
                        .metadata()
                        .is_ok_and(|metadata| copied_alike(&metadata, made))
                    && may_be_copied(entry);
                if alike {
                    if is_dir {
                        plain.insert(entry.path().to_path_buf());
                    }
                    continue;
                }
                entry.path()
            }
        };
        // a folder leaves the set with every folder above it, so none is left above one not in it
        plain.remove(apart);
        for folder in apart.ancestors().skip(1) {
            if !plain.remove(folder) {
                break;
            }
        }
    }
    Ok(plain)
}

/// Whether this account may read what the entry holds. A `clonefile` of a folder does not ask a
/// sandbox's rules this of what is inside, and would copy a file the sandbox keeps from reading.
fn may_be_copied(entry: &walkdir::DirEntry) -> bool {
    if entry.file_type().is_dir() {
        return readable_directory(entry.path()).is_ok();
    }
    entry.file_type().is_symlink() || may(entry.path(), libc::R_OK).is_ok()
}

/// Whether a `clonefile` of the folder an entry is in gives the entry's copy what the walk gives
/// it. `made` is the copy's top folder, on the volume the copy is on, and with the owner, group and
/// permissions that what is made in it gets.
fn copied_alike(metadata: &fs::Metadata, made: &fs::Metadata) -> bool {
    use std::os::macos::fs::MetadataExt as _;
    use std::os::unix::fs::MetadataExt;

    // `sys/stat.h`: a file whose contents are not on this machine (iCloud Drive's)
    const SF_DATALESS: u32 = 0x4000_0000;

    // the system may turn a clone's set-id bits off
    if (metadata.dev(), metadata.uid(), metadata.gid()) != (made.dev(), made.uid(), made.gid())
        || metadata.mode() & 0o6000 != 0
    {
        return false;
    }
    let file_type = metadata.file_type();
    if file_type.is_file() {
        // the walk links the copies of one file's names to each other
        return metadata.nlink() == 1
            && metadata.st_flags() & SF_DATALESS == 0
            && !is_locked(metadata);
    }
    // the walk gives the copy of a folder or a link none of its flags, and a link's no permissions
    metadata.st_flags() == 0
        && (file_type.is_dir()
            || file_type.is_symlink() && metadata.mode() & 0o777 == made.mode() & 0o777)
}

/// Whether the system refuses every change to the entry, its removal included.
fn is_locked(metadata: &fs::Metadata) -> bool {
    use std::os::macos::fs::MetadataExt;

    const LOCKED: u32 = libc::UF_IMMUTABLE | libc::UF_APPEND | libc::SF_IMMUTABLE | libc::SF_APPEND;
    metadata.st_flags() & LOCKED != 0
}

/// Clones a folder of [`plain_folders`] by one call. `false`, with nothing left at `to`, where the
/// system refused the call or the folder is no longer what was looked at: the walk then makes the
/// copy, and names what stands in its way.
fn clone_plain_folder(
    from: &Path,
    to: &Path,
    relative: &Path,
    made: &fs::Metadata,
    filter: &CopyFilter,
) -> Result<bool> {
    let cloned = clone_path_apfs(from, to, Cloned::Folder).is_ok()
        && finish_cloned_folder(from, to, relative, made, filter).unwrap_or(false);
    if !cloned && let Ok(left) = fs::symlink_metadata(to) {
        make_removable(to);
        // what is there is what the folder became meanwhile
        if left.is_dir() {
            fs::remove_dir_all(to)
        } else {
            fs::remove_file(to)
        }
        .map_err(at("removing the partial copy", to))?;
    }
    Ok(cloned)
}

/// Gives each folder of a clone its source's times, which the making of its entries changed.
/// `false` where the source is no longer what was looked at: the clone holds an entry the walk
/// leaves out, or one it copies otherwise.
fn finish_cloned_folder(
    from: &Path,
    to: &Path,
    relative: &Path,
    made: &fs::Metadata,
    filter: &CopyFilter,
) -> Result<bool> {
    let mut folders = Vec::new();
    for entry in walkdir::WalkDir::new(to) {
        let entry = entry?;
        let inside = entry
            .path()
            .strip_prefix(to)
            .map_err(|error| Error::Path(error.to_string()))?;
        let is_dir = entry.file_type().is_dir();
        // the folder itself can have become a link, which is cloned as one
        if entry.depth() == 0 && !is_dir || filter.excludes(&relative.join(inside), is_dir) {
            return Ok(false);
        }
        // The clone does not show another name of a file, or a set-id bit: the source does. A file
        // gone from there since is in the clone as it was.
        let source = from.join(inside);
        let metadata = match fs::symlink_metadata(&source) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && !is_dir => {
                entry.metadata()?
            }
            answer => answer.map_err(at("reading", &source))?,
        };
        if !copied_alike(&metadata, made) {
            return Ok(false);
        }
        if is_dir {
            folders.push((source, entry.into_path(), metadata));
        }
    }
    // after the walk above, whose reading of a folder is an access of it
    for (source, folder, metadata) in folders {
        set_times(&folder, &metadata, &source)?;
    }
    Ok(true)
}

/// Lets a copy that is to be removed be removed. A clone has its source's permissions and flags
/// from the start, and nothing can be removed from a read-only folder, or a locked file at all.
/// What cannot be changed is left for the removal to name.
fn make_removable(copy: &Path) {
    use std::os::unix::fs::PermissionsExt;

    let entries = walkdir::WalkDir::new(copy).follow_root_links(false);
    for entry in entries.into_iter().flatten() {
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if is_locked(&metadata)
            && !metadata.is_symlink()
            && let Ok(name) = c_path(entry.path())
        {
            // SAFETY: `name` is a null-terminated C string that lives for the call.
            unsafe { libc::chflags(name.as_ptr(), 0) };
        }
        let mode = metadata.permissions().mode();
        if metadata.is_dir() && mode & 0o700 != 0o700 {
            let _ = fs::set_permissions(entry.path(), fs::Permissions::from_mode(mode | 0o700));
        }
    }
}

/// Whether an entry has an access list, given to it or inherited as it was made.
fn has_access_list(path: &Path) -> Result<bool> {
    // `sys/acl.h`, which the `libc` crate does not declare
    const ACL_TYPE_EXTENDED: libc::c_int = 0x0000_0100;
    unsafe extern "C" {
        fn acl_get_link_np(path: *const libc::c_char, kind: libc::c_int) -> *mut libc::c_void;
        fn acl_free(list: *mut libc::c_void) -> libc::c_int;
    }

    let name = c_path(path)?;
    // SAFETY: `name` is a null-terminated C string that lives for the call.
    let list = unsafe { acl_get_link_np(name.as_ptr(), ACL_TYPE_EXTENDED) };
    if !list.is_null() {
        // SAFETY: `list` was allocated by `acl_get_link_np`, and is freed once.
        unsafe { acl_free(list) };
        return Ok(true);
    }
    let error = std::io::Error::last_os_error();
    // an entry with no list, and a filesystem that keeps none
    if matches!(error.raw_os_error(), Some(libc::ENOENT | libc::ENOTSUP)) {
        return Ok(false);
    }
    Err(at("reading the access list of", path)(error))
}

// What one `clonefile` copies: one entry, a folder of the workspace with all it holds, or the whole
// workspace, whose failure can be the source's or the destination's.
#[derive(Clone, Copy)]
enum Cloned {
    Entry,
    Folder,
    Workspace,
}

fn clone_path_apfs(from: &Path, to: &Path, cloned: Cloned) -> Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    // `sys/clonefile.h`: a link is cloned as a link, and not what it leads to
    const CLONE_NOFOLLOW: u32 = 0x0001;

    let source = CString::new(from.as_os_str().as_bytes())
        .map_err(|_| Error::Path(format!("path contains a null byte: {}", from.display())))?;
    let destination = CString::new(to.as_os_str().as_bytes())
        .map_err(|_| Error::Path(format!("path contains a null byte: {}", to.display())))?;
    let flags = match cloned {
        Cloned::Folder => CLONE_NOFOLLOW,
        Cloned::Entry | Cloned::Workspace => 0,
    };
    // SAFETY: `source` and `destination` are null-terminated C strings
    // built above, and both live for the duration of the call.
    let result = unsafe { libc::clonefile(source.as_ptr(), destination.as_ptr(), flags) };
    if result == 0 {
        return Ok(());
    }
    let error = std::io::Error::last_os_error();
    // The filesystem cannot clone (not APFS, or across volumes); any other failure is this
    // entry's (one this account may not read).
    if matches!(error.raw_os_error(), Some(libc::ENOTSUP | libc::EXDEV)) {
        return Err(Error::CowUnavailable(format!(
            "failed to clone {}: {error}",
            from.display()
        )));
    }
    Err(match cloned {
        Cloned::Entry | Cloned::Folder => at("cloning", from)(error),
        Cloned::Workspace => at("cloning the workspace into", to)(error),
    })
}

// macOS refuses `setxattr` on an entry without write permission, and most
// files carry an attribute (`com.apple.provenance`), so extended attributes
// never go onto an entry that already has a read-only mode.
#[derive(Clone, Copy)]
enum MetadataTarget {
    // `clonefile` already gave it the source's extended attributes, along
    // with its mode.
    ClonedFile,
    // made empty by `create_dir`: its attributes go on before its mode.
    Directory,
    Symlink,
}

fn copy_metadata_apfs(
    from: &Path,
    to: &Path,
    target: MetadataTarget,
    refusals: &mut Refusals,
) -> Result<()> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let metadata = fs::symlink_metadata(from).map_err(at("reading", from))?;
    // `clonefile` gave a file's copy its mode and times, and most often its owner. Setting what is
    // already so is one more change for the disk and for whoever watches it. A locked file goes on
    // to the calls below, which the system refuses: nothing could remove its copy.
    if matches!(target, MetadataTarget::ClonedFile) && !is_locked(&metadata) {
        let copy = fs::symlink_metadata(to).map_err(at("reading the copy of", from))?;
        if (copy.uid(), copy.gid(), copy.mode())
            == (metadata.uid(), metadata.gid(), metadata.mode())
        {
            return Ok(());
        }
    }
    let destination = c_path(to)?;
    copy_owner(&destination, &metadata, from, refusals)?;
    if !matches!(target, MetadataTarget::ClonedFile) {
        copy_xattrs_apfs(from, to, refusals)?;
    }
    if !matches!(target, MetadataTarget::Symlink) {
        fs::set_permissions(to, fs::Permissions::from_mode(metadata.mode()))
            .map_err(at("copying the mode of", from))?;
    }
    set_times(to, &metadata, from)
}

fn set_times(to: &Path, metadata: &fs::Metadata, from: &Path) -> Result<()> {
    use std::os::unix::fs::MetadataExt;

    let destination = c_path(to)?;
    let times = [
        libc::timespec {
            tv_sec: metadata.atime(),
            tv_nsec: metadata.atime_nsec(),
        },
        libc::timespec {
            tv_sec: metadata.mtime(),
            tv_nsec: metadata.mtime_nsec(),
        },
    ];
    // SAFETY: `destination` is a live C string and `times` contains exactly the
    // two timestamps expected by `utimensat`.
    if unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            destination.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        return Err(at("copying the times of", from)(
            std::io::Error::last_os_error(),
        ));
    }
    Ok(())
}

fn copy_xattrs_apfs(from_path: &Path, to: &Path, refusals: &mut Refusals) -> Result<()> {
    let failed = at("copying the extended attributes of", from_path);
    let from = c_path(from_path)?;
    let to = c_path(to)?;
    // SAFETY: `from` is a valid C path. A null buffer with size 0 asks the
    // kernel for the required list size.
    let size =
        unsafe { libc::listxattr(from.as_ptr(), std::ptr::null_mut(), 0, libc::XATTR_NOFOLLOW) };
    if size < 0 {
        return Err(failed(std::io::Error::last_os_error()));
    }
    let mut names = vec![0_u8; size as usize];
    // SAFETY: `names` was allocated with the size reported by the previous
    // `listxattr` call, and its pointer is valid for writes of that length.
    if size > 0
        && unsafe {
            libc::listxattr(
                from.as_ptr(),
                names.as_mut_ptr().cast(),
                names.len(),
                libc::XATTR_NOFOLLOW,
            )
        } < 0
    {
        return Err(failed(std::io::Error::last_os_error()));
    }
    for name in names
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
    {
        let name = std::ffi::CString::new(name)
            .map_err(|_| Error::Path("extended attribute name contains a null byte".into()))?;
        // SAFETY: `from` and `name` are valid C strings. A null buffer with
        // size 0 asks the kernel for this attribute's value length.
        let size = unsafe {
            libc::getxattr(
                from.as_ptr(),
                name.as_ptr(),
                std::ptr::null_mut(),
                0,
                0,
                libc::XATTR_NOFOLLOW,
            )
        };
        if size < 0 {
            return Err(failed(std::io::Error::last_os_error()));
        }
        let mut value = vec![0_u8; size as usize];
        // SAFETY: `value` was allocated with the exact size reported by
        // `getxattr`, and the path and attribute name are valid C strings.
        if size > 0
            && unsafe {
                libc::getxattr(
                    from.as_ptr(),
                    name.as_ptr(),
                    value.as_mut_ptr().cast(),
                    value.len(),
                    0,
                    libc::XATTR_NOFOLLOW,
                )
            } < 0
        {
            return Err(failed(std::io::Error::last_os_error()));
        }
        if let Err(error) = set_xattr_apfs(&to, &name, &value) {
            // one the system keeps to itself (`com.apple.rootless`): the copy goes without it
            if !refusals.attribute(&error) {
                return Err(failed(error));
            }
        }
    }
    Ok(())
}

fn set_xattr_apfs(to: &std::ffi::CStr, name: &std::ffi::CStr, value: &[u8]) -> std::io::Result<()> {
    // SAFETY: `to`, `name`, and `value` are valid for the duration of the
    // call. `XATTR_NOFOLLOW` keeps symlink behavior consistent.
    if unsafe {
        libc::setxattr(
            to.as_ptr(),
            name.as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
            libc::XATTR_NOFOLLOW,
        )
    } != 0
    {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn c_path(path: &Path) -> Result<std::ffi::CString> {
    use std::os::unix::ffi::OsStrExt;

    std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| Error::Path(format!("path contains a null byte: {}", path.display())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
    use std::path::PathBuf;
    use tempfile::TempDir;

    #[test]
    fn strategy_clones_and_removes_a_workspace() {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        fs::create_dir(&source).unwrap();
        fs::create_dir(source.join("nested")).unwrap();
        fs::write(source.join("nested/file.txt"), "hello").unwrap();
        let strategy = ApfsStrategy;

        strategy
            .copy_directory(&source, &destination, CopyMode::All, &CopyFilter::default())
            .unwrap();
        assert_eq!(
            fs::read_to_string(destination.join("nested/file.txt")).unwrap(),
            "hello"
        );
        strategy.remove_directory(&destination).unwrap();
        assert!(!destination.exists());
    }

    #[test]
    fn integration_environment_is_required_by_ci() {
        if std::env::var_os("RIFT_REQUIRE_APFS_TESTS").is_some() {
            let temp = TempDir::new().unwrap();
            let source = temp.path().join("source");
            let destination = temp.path().join("destination");
            fs::create_dir(&source).unwrap();
            assert!(
                ApfsStrategy
                    .copy_directory(&source, &destination, CopyMode::All, &CopyFilter::default())
                    .is_ok()
            );
        }
    }

    #[test]
    fn filtered_strategy_preserves_included_metadata_and_hard_links() {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        let nested = source.join("nested");
        fs::create_dir(&source).unwrap();
        fs::set_permissions(&source, fs::Permissions::from_mode(0o750)).unwrap();
        fs::create_dir(&nested).unwrap();
        fs::set_permissions(&nested, fs::Permissions::from_mode(0o710)).unwrap();
        let file = nested.join("file.txt");
        fs::write(&file, "hello").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o640)).unwrap();
        fs::hard_link(&file, nested.join("hard.txt")).unwrap();
        std::os::unix::fs::symlink("file.txt", nested.join("link.txt")).unwrap();
        fs::create_dir_all(source.join("node_modules/pkg")).unwrap();
        fs::write(source.join("node_modules/pkg/index.js"), "module").unwrap();

        ApfsStrategy
            .copy_directory(
                &source,
                &destination,
                CopyMode::Filtered,
                &CopyFilter::default(),
            )
            .unwrap();

        assert!(!destination.join("node_modules").exists());
        assert_eq!(
            fs::read_to_string(destination.join("nested/file.txt")).unwrap(),
            "hello"
        );
        assert_eq!(
            fs::read_link(destination.join("nested/link.txt")).unwrap(),
            Path::new("file.txt")
        );
        assert_eq!(
            fs::metadata(destination.join("nested/file.txt"))
                .unwrap()
                .ino(),
            fs::metadata(destination.join("nested/hard.txt"))
                .unwrap()
                .ino()
        );
        assert_eq!(
            fs::metadata(destination.join("nested/file.txt"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o640
        );
        assert_eq!(
            fs::metadata(destination.join("nested"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o710
        );
        assert_eq!(
            fs::metadata(&destination).unwrap().permissions().mode() & 0o777,
            0o750
        );
    }

    #[test]
    fn filtered_strategy_honors_configured_excludes() {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        fs::create_dir(&source).unwrap();
        fs::create_dir_all(source.join("fixtures")).unwrap();
        fs::write(source.join("fixtures/large.bin"), "data").unwrap();
        fs::create_dir_all(source.join("dist")).unwrap();
        fs::write(source.join("dist/bundle.js"), "bundle").unwrap();
        fs::create_dir_all(source.join("node_modules/pkg")).unwrap();
        fs::write(source.join("node_modules/pkg/index.js"), "module").unwrap();

        ApfsStrategy
            .copy_directory(
                &source,
                &destination,
                CopyMode::Filtered,
                &CopyFilter::new(
                    &["fixtures".to_owned()],
                    &["dist".to_owned()],
                    GitEntries::ALL,
                    true,
                )
                .unwrap(),
            )
            .unwrap();

        assert!(!destination.join("fixtures").exists());
        assert!(!destination.join("node_modules").exists());
        assert_eq!(
            fs::read_to_string(destination.join("dist/bundle.js")).unwrap(),
            "bundle"
        );
    }

    fn set_xattr(path: &Path, name: &str, value: &[u8]) {
        let path = c_path(path).unwrap();
        let name = std::ffi::CString::new(name).unwrap();
        // SAFETY: `path`, `name`, and `value` are valid for the duration of the call.
        let result = unsafe {
            libc::setxattr(
                path.as_ptr(),
                name.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
                libc::XATTR_NOFOLLOW,
            )
        };
        assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
    }

    fn xattr_len(path: &Path, name: &str) -> isize {
        let path = c_path(path).unwrap();
        let name = std::ffi::CString::new(name).unwrap();
        // SAFETY: a null buffer with size 0 asks the kernel for the value's length.
        unsafe {
            libc::getxattr(
                path.as_ptr(),
                name.as_ptr(),
                std::ptr::null_mut(),
                0,
                0,
                libc::XATTR_NOFOLLOW,
            )
        }
    }

    // A regular file another account owns, linked into `dir` (a hard link keeps its owner), or
    // nothing where this machine has none this account may link: an account that is not root
    // cannot make one.
    fn foreign_file_in(dir: &Path) -> Option<PathBuf> {
        // SAFETY: `geteuid` reads the process's effective user id and cannot fail.
        let me = unsafe { libc::geteuid() };
        // root may give any owner: nothing is refused it
        if me == 0 {
            return None;
        }
        let linked = dir.join("foreign");
        ["/Library/Preferences", "/private/var/db"]
            .iter()
            .filter_map(|folder| fs::read_dir(folder).ok())
            .flatten()
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .filter(|path| {
                fs::symlink_metadata(path)
                    .is_ok_and(|metadata| metadata.is_file() && metadata.uid() != me)
                    && fs::read(path).is_ok()
            })
            .find(|path| fs::hard_link(path, &linked).is_ok())
            .map(|_| linked)
    }

    #[test]
    fn a_rift_keeps_its_own_owner_for_an_entry_another_account_owns() {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        fs::create_dir(&source).unwrap();
        fs::write(source.join("own.txt"), "mine").unwrap();
        let Some(foreign) = foreign_file_in(&source) else {
            eprintln!("skipped: no file of another account could be linked here");
            return;
        };

        let report = ApfsStrategy
            .copy_directory(
                &source,
                &destination,
                CopyMode::Filtered,
                &CopyFilter::default(),
            )
            .unwrap();

        assert_eq!(report.owners_not_kept, 1);
        let copy = destination.join("foreign");
        assert_eq!(fs::read(&copy).unwrap(), fs::read(&foreign).unwrap());
        // the group goes on where this account is in it (a file of root's in `staff`, as most
        // under `/Library/Preferences` are)
        let group = fs::metadata(&foreign).unwrap().gid();
        // SAFETY: a null list with size 0 asks for the number of groups; the second call fills
        // a list of that size.
        let groups = unsafe {
            let count = libc::getgroups(0, std::ptr::null_mut());
            let mut groups = vec![0; count as usize];
            libc::getgroups(count, groups.as_mut_ptr());
            groups
        };
        if groups.contains(&group) {
            assert_eq!(fs::metadata(&copy).unwrap().gid(), group);
        }
        // SAFETY: `geteuid` reads the process's effective user id and cannot fail.
        assert_eq!(fs::metadata(&copy).unwrap().uid(), unsafe {
            libc::geteuid()
        });
        assert_eq!(
            fs::read_to_string(destination.join("own.txt")).unwrap(),
            "mine"
        );
    }

    #[test]
    fn a_copy_that_must_keep_every_owner_fails_naming_the_entry_and_what_it_was_doing() {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("source");
        fs::create_dir(&source).unwrap();
        let Some(foreign) = foreign_file_in(&source) else {
            eprintln!("skipped: no file of another account could be linked here");
            return;
        };

        let error = clone_filtered_directory_apfs(
            &source,
            &temp.path().join("destination"),
            &CopyFilter::default(),
            &mut Refusals::fail(),
        )
        .unwrap_err();

        assert!(
            matches!(&error, Error::Fs { operation: "copying the owner of", path, .. } if *path == foreign),
            "{error}"
        );
        assert!(
            error
                .to_string()
                .starts_with(&format!("copying the owner of {}: ", foreign.display())),
            "{error}"
        );
    }

    // A source holding what this account may not read, each kind of refusal once: a file of
    // mode 000, a folder of mode 000, a folder of mode 644 (its names may be listed, nothing in it
    // reached), and a file whose mode lets it be read but an access list refuses. Answers the
    // modes to put back, so the temporary folder can be removed.
    fn source_with_unreadable_entries(temp: &Path) -> (PathBuf, Vec<(PathBuf, u32)>) {
        let source = temp.join("source");
        fs::create_dir_all(source.join("kept/deeper")).unwrap();
        fs::write(source.join("kept/deeper/file.txt"), "kept").unwrap();
        fs::write(source.join("readable.txt"), "readable").unwrap();
        fs::write(source.join("secret.key"), "key").unwrap();
        fs::create_dir(source.join("locked")).unwrap();
        fs::write(source.join("locked/inside.txt"), "inside").unwrap();
        fs::create_dir(source.join("listed")).unwrap();
        fs::write(source.join("listed/inside.txt"), "inside").unwrap();
        fs::write(source.join("denied.txt"), "denied").unwrap();
        // macOS's own `chmod`: a GNU one on the path (Nix's) has no access lists
        let denied = std::process::Command::new("/bin/chmod")
            .args(["+a", &format!("user:{} deny read", whoami()), "denied.txt"])
            .current_dir(&source)
            .status()
            .unwrap();
        assert!(denied.success(), "an access list could not be set");
        // (entry, its refusing mode, the mode to put back)
        let modes = [
            (source.join("secret.key"), 0o000, 0o600),
            (source.join("locked"), 0o000, 0o755),
            (source.join("listed"), 0o644, 0o755),
        ];
        for (path, refusing, _) in &modes {
            fs::set_permissions(path, fs::Permissions::from_mode(*refusing)).unwrap();
        }
        let restore = modes
            .into_iter()
            .map(|(path, _, back)| (path, back))
            .collect();
        (source, restore)
    }

    fn whoami() -> String {
        let out = std::process::Command::new("id")
            .arg("-un")
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn restore(modes: &[(PathBuf, u32)]) {
        for (path, mode) in modes {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(*mode));
        }
    }

    fn running_as_root() -> bool {
        // SAFETY: `geteuid` reads the process's effective user id and cannot fail.
        unsafe { libc::geteuid() == 0 }
    }

    #[test]
    fn a_rift_leaves_out_what_this_account_may_not_read_and_names_it() {
        if running_as_root() {
            eprintln!("skipped: root may read any file");
            return;
        }
        let temp = TempDir::new().unwrap();
        let (source, modes) = source_with_unreadable_entries(temp.path());
        let destination = temp.path().join("destination");

        let copied = ApfsStrategy.copy_directory(
            &source,
            &destination,
            CopyMode::Filtered,
            &CopyFilter::default(),
        );
        restore(&modes);
        let report = copied.unwrap();

        let mut left_out = report.unreadable_left_out.clone();
        left_out.sort();
        assert_eq!(
            left_out,
            ["denied.txt", "listed", "locked", "secret.key"].map(PathBuf::from)
        );
        for gone in ["denied.txt", "listed", "locked", "secret.key"] {
            assert!(
                fs::symlink_metadata(destination.join(gone)).is_err(),
                "{gone} was copied"
            );
        }
        assert_eq!(
            fs::read_to_string(destination.join("readable.txt")).unwrap(),
            "readable"
        );
        assert_eq!(
            fs::read_to_string(destination.join("kept/deeper/file.txt")).unwrap(),
            "kept"
        );
        assert_eq!(report.special_files_left_out, 0);
    }

    #[test]
    fn a_whole_tree_copy_leaves_out_and_names_what_it_may_not_read() {
        if running_as_root() {
            eprintln!("skipped: root may read any file");
            return;
        }
        let temp = TempDir::new().unwrap();
        let (source, modes) = source_with_unreadable_entries(temp.path());
        let destination = temp.path().join("destination");

        let copied = ApfsStrategy.copy_directory(
            &source,
            &destination,
            CopyMode::All,
            &CopyFilter::default(),
        );
        restore(&modes);
        let report = copied.unwrap();

        let mut left_out = report.unreadable_left_out.clone();
        left_out.sort();
        assert_eq!(
            left_out,
            ["denied.txt", "listed", "locked", "secret.key"].map(PathBuf::from)
        );
        assert_eq!(
            fs::read_to_string(destination.join("kept/deeper/file.txt")).unwrap(),
            "kept"
        );
    }

    #[test]
    fn an_entry_of_the_root_s_git_it_may_not_read_fails_the_copy_naming_it() {
        if running_as_root() {
            eprintln!("skipped: root may read any file");
            return;
        }
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("source");
        let pack = source.join(".git/objects/pack/pack-1.pack");
        fs::create_dir_all(pack.parent().unwrap()).unwrap();
        fs::write(&pack, "pack").unwrap();
        fs::set_permissions(&pack, fs::Permissions::from_mode(0o000)).unwrap();

        let error = ApfsStrategy
            .copy_directory(
                &source,
                &temp.path().join("destination"),
                CopyMode::Filtered,
                &CopyFilter::default(),
            )
            .unwrap_err();
        fs::set_permissions(&pack, fs::Permissions::from_mode(0o600)).unwrap();

        assert!(
            matches!(&error, Error::Fs { operation: "cloning", path, .. } if *path == pack),
            "{error}"
        );
    }

    #[test]
    fn an_attribute_the_system_keeps_to_itself_is_left_off_a_rift() {
        let temp = TempDir::new().unwrap();
        let folder = temp.path().join("folder");
        fs::create_dir(&folder).unwrap();
        let to = c_path(&folder).unwrap();

        let Err(refused) = set_xattr_apfs(&to, c"com.apple.rootless", b"") else {
            eprintln!(
                "skipped: this Mac lets the attribute be set (System Integrity Protection off)"
            );
            return;
        };

        let mut rift = Refusals::note();
        assert!(rift.attribute(&refused), "{refused}");
        assert_eq!(rift.report.attributes_not_kept, 1);
        assert!(!Refusals::fail().attribute(&refused));
    }

    // A socket's path may be at most 104 bytes on macOS, shorter than a temporary folder's nested
    // paths: it is bound beside the temporary folder's root and moved into place.
    fn make_socket(temp: &Path, path: &Path) -> std::os::unix::net::UnixListener {
        let bound = temp.join("s");
        let listener = std::os::unix::net::UnixListener::bind(&bound).unwrap();
        fs::rename(&bound, path).unwrap();
        listener
    }

    fn make_fifo(path: &Path) {
        let name = c_path(path).unwrap();
        // SAFETY: `name` is a valid C path and the mode is a plain permission mask.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
    }

    // git's file-system monitor keeps its socket in the repository's `.git`; one in a repository
    // nested in the workspace is copied with the rest of it.
    fn workspace_with_special_files(temp: &Path) -> (PathBuf, std::os::unix::net::UnixListener) {
        let source = temp.join("source");
        fs::create_dir_all(source.join("nested/.git")).unwrap();
        fs::write(source.join("nested/.git/HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(source.join("file.txt"), "kept").unwrap();
        let listener = make_socket(temp, &source.join("nested/.git/fsmonitor--daemon.ipc"));
        make_fifo(&source.join("pipe"));
        (source, listener)
    }

    #[test]
    fn a_rift_leaves_out_sockets_and_fifos_and_counts_them() {
        let temp = TempDir::new().unwrap();
        let (source, _listener) = workspace_with_special_files(temp.path());
        let destination = temp.path().join("destination");

        let report = ApfsStrategy
            .copy_directory(
                &source,
                &destination,
                CopyMode::Filtered,
                &CopyFilter::default(),
            )
            .unwrap();

        assert_eq!(report.special_files_left_out, 2);
        assert_eq!(
            fs::read_to_string(destination.join("file.txt")).unwrap(),
            "kept"
        );
        assert_eq!(
            fs::read_to_string(destination.join("nested/.git/HEAD")).unwrap(),
            "ref: refs/heads/main\n"
        );
        for left_out in ["nested/.git/fsmonitor--daemon.ipc", "pipe"] {
            assert!(
                fs::symlink_metadata(destination.join(left_out)).is_err(),
                "{left_out} was copied"
            );
        }
    }

    #[test]
    fn a_nested_git_left_out_is_not_named_among_what_it_may_not_read() {
        if running_as_root() {
            eprintln!("skipped: root may read any file");
            return;
        }
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("source");
        let git = source.join("vendor/lib/.git");
        fs::create_dir_all(&git).unwrap();
        fs::write(source.join("vendor/lib/lib.ts"), "lib").unwrap();
        fs::set_permissions(&git, fs::Permissions::from_mode(0o000)).unwrap();
        let filter = CopyFilter::new(
            &[],
            &[],
            GitEntries {
                root: true,
                nested: false,
            },
            false,
        )
        .unwrap();

        let destination = temp.path().join("destination");
        let report =
            ApfsStrategy.copy_directory(&source, &destination, CopyMode::Filtered, &filter);
        fs::set_permissions(&git, fs::Permissions::from_mode(0o700)).unwrap();

        assert!(report.unwrap().unreadable_left_out.is_empty());
        assert!(destination.join("vendor/lib/lib.ts").is_file());
        assert!(!destination.join("vendor/lib/.git").exists());
    }

    #[test]
    fn a_nested_git_left_out_takes_git_s_monitor_socket_with_it() {
        let temp = TempDir::new().unwrap();
        let (source, _listener) = workspace_with_special_files(temp.path());
        let destination = temp.path().join("destination");

        let report = ApfsStrategy
            .copy_directory(
                &source,
                &destination,
                CopyMode::Filtered,
                &CopyFilter::new(
                    &[],
                    &[],
                    GitEntries {
                        root: true,
                        nested: false,
                    },
                    true,
                )
                .unwrap(),
            )
            .unwrap();

        // the FIFO beside the source is still left out by kind; the socket goes with its `.git`
        assert_eq!(report.special_files_left_out, 1);
        assert!(fs::symlink_metadata(destination.join("nested/.git")).is_err());
        assert!(destination.join("nested").is_dir());
        assert_eq!(
            fs::read_to_string(destination.join("file.txt")).unwrap(),
            "kept"
        );
    }

    #[test]
    fn a_whole_tree_clone_keeps_sockets_and_fifos_as_the_system_clones_them() {
        let temp = TempDir::new().unwrap();
        let (source, _listener) = workspace_with_special_files(temp.path());
        let destination = temp.path().join("destination");

        let report = ApfsStrategy
            .copy_directory(&source, &destination, CopyMode::All, &CopyFilter::default())
            .unwrap();

        assert_eq!(report, CopyReport::default());
        assert_eq!(
            fs::read_to_string(destination.join("file.txt")).unwrap(),
            "kept"
        );
        let kept = |path: &str| {
            fs::symlink_metadata(destination.join(path))
                .unwrap()
                .file_type()
        };
        assert!(kept("nested/.git/fsmonitor--daemon.ipc").is_socket());
        assert!(kept("pipe").is_fifo());
    }

    #[test]
    fn a_copy_that_must_be_the_source_fails_on_the_first_special_file_naming_it() {
        let temp = TempDir::new().unwrap();
        let (source, _listener) = workspace_with_special_files(temp.path());

        let error = clone_filtered_directory_apfs(
            &source,
            &temp.path().join("destination"),
            &CopyFilter::default(),
            &mut Refusals::fail(),
        )
        .unwrap_err();

        assert!(
            matches!(&error, Error::UnsupportedEntry(path)
                if *path == source.join("nested/.git/fsmonitor--daemon.ipc") || *path == source.join("pipe")),
            "{error}"
        );
    }

    // Git's objects are read-only, and macOS gives most files an attribute
    // (`com.apple.provenance`): a nested repository is enough to meet both.
    #[test]
    fn filtered_strategy_copies_read_only_entries_with_xattrs() {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        let locked = source.join("locked");
        fs::create_dir(&source).unwrap();
        fs::create_dir(&locked).unwrap();
        let file = locked.join("object");
        fs::write(&file, "blob").unwrap();
        fs::hard_link(&file, locked.join("object-link")).unwrap();
        for path in [&file, &locked] {
            set_xattr(path, "com.example.tag", b"kept");
        }
        fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();

        let copied = ApfsStrategy.copy_directory(
            &source,
            &destination,
            CopyMode::Filtered,
            &CopyFilter::default(),
        );
        // lets TempDir remove both trees, whatever the copy did
        for dir in [&locked, &destination.join("locked")] {
            if dir.exists() {
                fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        copied.unwrap();

        let copied_file = destination.join("locked/object");
        assert_eq!(fs::read_to_string(&copied_file).unwrap(), "blob");
        assert_eq!(
            fs::metadata(&copied_file).unwrap().permissions().mode() & 0o777,
            0o444
        );
        assert_eq!(
            fs::metadata(&copied_file).unwrap().ino(),
            fs::metadata(destination.join("locked/object-link"))
                .unwrap()
                .ino()
        );
        assert_eq!(xattr_len(&copied_file, "com.example.tag"), 4);
        assert_eq!(xattr_len(&destination.join("locked"), "com.example.tag"), 4);
    }

    // What a copy is to keep of each entry under `root`, by its path from there.
    fn facts(root: &Path) -> std::collections::BTreeMap<PathBuf, [i64; 7]> {
        walkdir::WalkDir::new(root)
            .into_iter()
            .map(|entry| {
                let path = entry.unwrap().into_path();
                let metadata = fs::symlink_metadata(&path).unwrap();
                let is_dir = metadata.is_dir();
                let facts = [
                    i64::from(metadata.mode()),
                    i64::from(metadata.uid()),
                    i64::from(metadata.gid()),
                    metadata.mtime(),
                    metadata.mtime_nsec(),
                    if is_dir { 0 } else { metadata.len() as i64 },
                    xattr_len(&path, "com.example.tag") as i64,
                ];
                (path.strip_prefix(root).unwrap().to_path_buf(), facts)
            })
            .collect()
    }

    fn set_old_times(path: &Path, seconds: i64) {
        let time = libc::timespec {
            tv_sec: seconds,
            tv_nsec: 123_456_789,
        };
        let path = c_path(path).unwrap();
        // SAFETY: `path` is a valid C string and the array holds the two times the call reads.
        let result = unsafe {
            libc::utimensat(
                libc::AT_FDCWD,
                path.as_ptr(),
                [time, time].as_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
    }

    fn set_flags(path: &Path, flags: u32) {
        let path = c_path(path).unwrap();
        // SAFETY: `path` is a valid C string that lives for the call.
        let result = unsafe { libc::chflags(path.as_ptr(), flags) };
        assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
    }

    fn set_link_mode(path: &Path, mode: libc::mode_t) {
        let path = c_path(path).unwrap();
        // SAFETY: `path` is a valid C string that lives for the call.
        let result = unsafe {
            libc::fchmodat(
                libc::AT_FDCWD,
                path.as_ptr(),
                mode,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
    }

    // A group this account may give a file, other than the one `path` has.
    fn another_group(path: &Path) -> Option<u32> {
        // SAFETY: a null list with size 0 asks for the number of groups; the second call fills a
        // list of that size.
        let groups = unsafe {
            let count = libc::getgroups(0, std::ptr::null_mut());
            let mut groups = vec![0; count as usize];
            libc::getgroups(count, groups.as_mut_ptr());
            groups
        };
        let own = fs::metadata(path).unwrap().gid();
        groups.into_iter().find(|group| *group != own)
    }

    fn plain_in(source: &Path, copy: &Path) -> Vec<PathBuf> {
        let made = fs::symlink_metadata(copy).unwrap();
        let mut plain: Vec<_> = plain_folders(source, copy, &made, &CopyFilter::default())
            .unwrap()
            .into_iter()
            .map(|folder| folder.strip_prefix(source).unwrap().to_path_buf())
            .collect();
        plain.sort();
        plain
    }

    #[test]
    fn a_folder_cloned_whole_keeps_what_the_walk_keeps() {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        let whole = source.join("whole");
        fs::create_dir_all(whole.join("deep/empty")).unwrap();
        fs::write(whole.join("deep/file.txt"), "kept").unwrap();
        fs::write(whole.join("read-only"), "kept").unwrap();
        std::os::unix::fs::symlink("nowhere", whole.join("deep/link")).unwrap();
        for tagged in ["", "deep", "deep/file.txt"] {
            set_xattr(&whole.join(tagged), "com.example.tag", b"kept");
        }
        fs::set_permissions(whole.join("read-only"), fs::Permissions::from_mode(0o444)).unwrap();
        fs::set_permissions(whole.join("deep/empty"), fs::Permissions::from_mode(0o1710)).unwrap();
        // beside it, a folder the walk makes, with one in it that is cloned whole
        fs::create_dir_all(source.join("walked/node_modules")).unwrap();
        fs::create_dir_all(source.join("walked/inside")).unwrap();
        fs::write(source.join("walked/file.txt"), "kept").unwrap();
        fs::set_permissions(
            source.join("walked/file.txt"),
            fs::Permissions::from_mode(0o4755),
        )
        .unwrap();
        fs::write(source.join("walked/inside/file.txt"), "kept").unwrap();
        for (nth, entry) in walkdir::WalkDir::new(&source)
            .contents_first(true)
            .into_iter()
            .enumerate()
        {
            set_old_times(entry.unwrap().path(), 1_600_000_000 + nth as i64);
        }
        let mut expected = facts(&source);
        expected.remove(Path::new("walked/node_modules"));

        let report = ApfsStrategy
            .copy_directory(
                &source,
                &destination,
                CopyMode::Filtered,
                &CopyFilter::default(),
            )
            .unwrap();

        assert_eq!(report, CopyReport::default());
        assert_eq!(facts(&destination), expected);
        assert_eq!(
            fs::read_link(destination.join("whole/deep/link")).unwrap(),
            Path::new("nowhere")
        );
        assert_eq!(
            plain_in(&source, &destination),
            ["walked/inside", "whole", "whole/deep", "whole/deep/empty"].map(PathBuf::from)
        );
    }

    // Each folder holds, two levels down, one entry that a clone of the folder copies otherwise
    // than the walk, and beside it a folder that holds nothing of the kind.
    #[test]
    fn a_folder_is_cloned_whole_only_where_the_walk_makes_the_same_copy() {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("source");
        let copy = temp.path().join("copy");
        let odd = |name: &str| {
            fs::create_dir_all(source.join(name).join("beside")).unwrap();
            fs::create_dir_all(source.join(name).join("deep")).unwrap();
            let entry = source.join(name).join("deep/entry");
            fs::write(&entry, "kept").unwrap();
            entry
        };
        fs::create_dir(temp.path().join("copy")).unwrap();
        odd("nothing");
        let excluded = odd("excluded");
        fs::create_dir(excluded.with_file_name("node_modules")).unwrap();
        let linked = odd("linked");
        fs::hard_link(&linked, linked.with_file_name("again")).unwrap();
        let fifo = odd("fifo");
        make_fifo(&fifo.with_file_name("pipe"));
        let set_id = odd("set-id");
        fs::set_permissions(&set_id, fs::Permissions::from_mode(0o4755)).unwrap();
        let set_id_folder = odd("set-id-folder").with_file_name("folder");
        fs::create_dir(&set_id_folder).unwrap();
        // refused, or dropped without a word, by a sandbox
        let _ = fs::set_permissions(&set_id_folder, fs::Permissions::from_mode(0o2755));
        let has_set_id = |path: &Path| fs::metadata(path).unwrap().mode() & 0o6000 != 0;
        let set_id_kept = has_set_id(&set_id);
        let set_id_folder_kept = has_set_id(&set_id_folder);
        let locked_file = odd("locked-file");
        set_flags(&locked_file, libc::UF_IMMUTABLE);
        let locked_folder = odd("locked-folder").with_file_name("folder");
        fs::create_dir(&locked_folder).unwrap();
        set_flags(&locked_folder, libc::UF_IMMUTABLE);
        let refused = odd("refused").with_file_name("folder");
        fs::create_dir(&refused).unwrap();
        fs::set_permissions(&refused, fs::Permissions::from_mode(0o000)).unwrap();
        // empty, and its names may be listed: only entering it is refused
        let listed = odd("listed").with_file_name("folder");
        fs::create_dir(&listed).unwrap();
        fs::set_permissions(&listed, fs::Permissions::from_mode(0o644)).unwrap();
        let unread = odd("unread");
        fs::set_permissions(&unread, fs::Permissions::from_mode(0o200)).unwrap();
        let link = odd("link").with_file_name("link");
        std::os::unix::fs::symlink("nowhere", &link).unwrap();
        set_link_mode(&link, 0o700);
        let grouped = odd("grouped");
        let group = another_group(&grouped);
        if let Some(group) = group {
            std::os::unix::fs::chown(&grouped, None, Some(group)).unwrap();
        }

        let plain = plain_in(&source, &copy);
        // lets TempDir remove the tree
        set_flags(&locked_file, 0);
        set_flags(&locked_folder, 0);
        fs::set_permissions(&refused, fs::Permissions::from_mode(0o700)).unwrap();

        // root is refused nothing
        // SAFETY: `geteuid` reads the process's effective user id and cannot fail.
        let is_root = unsafe { libc::geteuid() } == 0;
        let mut expected = Vec::new();
        for name in [
            "excluded",
            "fifo",
            "grouped",
            "link",
            "linked",
            "listed",
            "locked-file",
            "locked-folder",
            "nothing",
            "refused",
            "set-id",
            "set-id-folder",
            "unread",
        ] {
            let is_plain = name == "nothing"
                || name == "grouped" && group.is_none()
                || ["refused", "listed", "unread"].contains(&name) && is_root
                || name == "set-id" && !set_id_kept
                || name == "set-id-folder" && !set_id_folder_kept;
            if is_plain {
                expected.push(PathBuf::from(name));
            }
            expected.push(Path::new(name).join("beside"));
            if is_plain {
                expected.push(Path::new(name).join("deep"));
            }
            if ["refused", "listed"].contains(&name) && is_root
                || name == "set-id-folder" && !set_id_folder_kept
            {
                expected.push(Path::new(name).join("deep/folder"));
            }
        }
        assert_eq!(plain, expected);
    }

    #[test]
    fn a_file_of_another_group_keeps_it_in_the_copy() {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        fs::create_dir_all(source.join("nested")).unwrap();
        let file = source.join("nested/file.txt");
        fs::write(&file, "kept").unwrap();
        let Some(group) = another_group(&file) else {
            eprintln!("skipped: this account is in one group");
            return;
        };
        std::os::unix::fs::chown(&file, None, Some(group)).unwrap();

        ApfsStrategy
            .copy_directory(
                &source,
                &destination,
                CopyMode::Filtered,
                &CopyFilter::default(),
            )
            .unwrap();

        assert_eq!(facts(&destination), facts(&source));
    }

    // A folder with one folder in it, read-only, which holds one file; what a clone of it is
    // judged by; and the call that clones it with nothing looked at before.
    struct Late {
        temp: TempDir,
        source: PathBuf,
        deep: PathBuf,
        destination: PathBuf,
    }

    impl Late {
        fn new() -> Self {
            let temp = TempDir::new().unwrap();
            let source = temp.path().join("source");
            let deep = source.join("deep");
            let destination = temp.path().join("destination");
            fs::create_dir_all(&deep).unwrap();
            fs::write(deep.join("file.txt"), "kept").unwrap();
            fs::create_dir(temp.path().join("made")).unwrap();
            Self {
                temp,
                source,
                deep,
                destination,
            }
        }

        fn clone(&self) -> Result<bool> {
            let filter = CopyFilter::new(
                &["/nested/deep/secret".to_owned()],
                &[],
                GitEntries::ALL,
                false,
            )?;
            let made = fs::symlink_metadata(self.temp.path().join("made")).unwrap();
            fs::set_permissions(&self.deep, fs::Permissions::from_mode(0o555)).unwrap();
            let cloned = clone_plain_folder(
                &self.source,
                &self.destination,
                Path::new("nested"),
                &made,
                &filter,
            );
            fs::set_permissions(&self.deep, fs::Permissions::from_mode(0o755)).unwrap();
            if self.destination.exists() {
                make_removable(&self.destination);
            }
            cloned
        }
    }

    #[test]
    fn a_folder_that_changed_since_the_look_is_not_cloned_and_leaves_nothing() {
        let unchanged = Late::new();
        assert!(unchanged.clone().unwrap());
        assert_eq!(
            fs::read_to_string(unchanged.destination.join("deep/file.txt")).unwrap(),
            "kept"
        );

        type Change = fn(&Path);
        let changes: [(&str, Change); 7] = [
            ("an entry to leave out came", |deep| {
                fs::write(deep.join("secret"), "left out").unwrap();
            }),
            ("a special file came", |deep| make_fifo(&deep.join("pipe"))),
            ("a file got another name", |deep| {
                fs::hard_link(deep.join("file.txt"), deep.join("again")).unwrap();
            }),
            ("a file was locked", |deep| {
                set_flags(&deep.join("file.txt"), libc::UF_IMMUTABLE);
            }),
            ("a file got a set-id bit", |deep| {
                let set = fs::Permissions::from_mode(0o4755);
                fs::set_permissions(deep.join("file.txt"), set).unwrap();
            }),
            ("a file got another group", |deep| {
                let file = deep.join("file.txt");
                if let Some(group) = another_group(&file) {
                    std::os::unix::fs::chown(&file, None, Some(group)).unwrap();
                }
            }),
            ("a folder was hidden", |deep| {
                fs::create_dir(deep.join("hidden")).unwrap();
                set_flags(&deep.join("hidden"), libc::UF_HIDDEN);
            }),
        ];
        for (what, change) in changes {
            let late = Late::new();
            let file = late.deep.join("file.txt");
            change(&late.deep);
            // a sandbox can drop the bit without a word, and an account can be in one group
            let changed = match what {
                "a file got a set-id bit" => fs::metadata(&file).unwrap().mode() & 0o4000 != 0,
                "a file got another group" => another_group(&file).is_some(),
                _ => true,
            };

            let cloned = late.clone();
            set_flags(&file, 0);
            assert_eq!(cloned.unwrap(), !changed, "{what}");
            assert_eq!(late.destination.exists(), !changed, "{what}");
        }
    }

    #[test]
    fn a_folder_that_became_a_link_is_not_copied_through_it() {
        let late = Late::new();
        let outside = late.temp.path().join("outside");
        fs::rename(&late.source, &outside).unwrap();
        std::os::unix::fs::symlink(&outside, &late.source).unwrap();

        let cloned = late.clone();

        assert!(!cloned.unwrap());
        assert!(fs::symlink_metadata(&late.destination).is_err());
        assert!(outside.join("deep/file.txt").exists());
    }

    #[test]
    fn a_folder_that_became_a_file_is_not_cloned_and_leaves_nothing() {
        let late = Late::new();
        let file = late.temp.path().join("file");
        fs::write(&file, "kept").unwrap();
        let made = fs::symlink_metadata(late.temp.path().join("made")).unwrap();

        let cloned = clone_plain_folder(
            &file,
            &late.destination,
            Path::new("nested"),
            &made,
            &CopyFilter::default(),
        );

        assert!(!cloned.unwrap());
        assert!(!late.destination.exists());
    }

    #[test]
    fn what_a_link_leads_to_is_not_made_removable() {
        let temp = TempDir::new().unwrap();
        let inside = temp.path().join("outside/inside");
        fs::create_dir_all(&inside).unwrap();
        fs::set_permissions(&inside, fs::Permissions::from_mode(0o555)).unwrap();
        let copy = temp.path().join("copy");
        fs::create_dir(&copy).unwrap();
        for link in [temp.path().join("link"), copy.join("link")] {
            std::os::unix::fs::symlink(temp.path().join("outside"), link).unwrap();
        }

        make_removable(&temp.path().join("link"));
        make_removable(&copy);

        assert_eq!(fs::metadata(&inside).unwrap().mode() & 0o777, 0o555);
    }

    #[test]
    fn a_file_gone_since_the_clone_stays_in_it() {
        let late = Late::new();
        let made = fs::symlink_metadata(late.temp.path().join("made")).unwrap();
        clone_path_apfs(&late.source, &late.destination, Cloned::Folder).unwrap();
        fs::remove_file(late.deep.join("file.txt")).unwrap();

        let finished = finish_cloned_folder(
            &late.source,
            &late.destination,
            Path::new("nested"),
            &made,
            &CopyFilter::default(),
        );

        assert!(finished.unwrap());
        assert_eq!(
            fs::read_to_string(late.destination.join("deep/file.txt")).unwrap(),
            "kept"
        );
    }

    #[test]
    fn a_failed_copy_that_holds_a_read_only_folder_can_be_removed() {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        // the walk's order is the system's: one read-only folder at least comes before the failure
        let read_only: Vec<_> = (0..8)
            .map(|nth| source.join(format!("folder-{nth}/read-only")))
            .collect();
        for folder in &read_only {
            fs::create_dir_all(folder).unwrap();
            fs::write(folder.join("file.txt"), "kept").unwrap();
            fs::set_permissions(folder, fs::Permissions::from_mode(0o555)).unwrap();
        }
        fs::create_dir(source.join("folder-9")).unwrap();
        let locked = source.join("folder-9/locked.txt");
        fs::write(&locked, "kept").unwrap();
        set_flags(&locked, libc::UF_IMMUTABLE);

        let copied = ApfsStrategy.copy_directory(
            &source,
            &destination,
            CopyMode::Filtered,
            &CopyFilter::default(),
        );
        // lets TempDir remove the source
        set_flags(&locked, 0);
        for folder in &read_only {
            fs::set_permissions(folder, fs::Permissions::from_mode(0o755)).unwrap();
        }

        copied.unwrap_err();
        assert!(destination.read_dir().unwrap().next().is_some());
        ApfsStrategy.remove_directory(&destination).unwrap();
        assert!(!destination.exists());
    }

    #[test]
    fn a_copy_that_inherits_an_access_list_clones_no_folder_whole() {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("source");
        fs::create_dir_all(source.join("nested")).unwrap();
        fs::write(source.join("nested/file.txt"), "kept").unwrap();
        let listed = temp.path().join("listed");
        fs::create_dir(&listed).unwrap();
        let status = std::process::Command::new("/bin/chmod")
            .args(["+a", "everyone allow read,file_inherit,directory_inherit"])
            .arg(&listed)
            .status()
            .unwrap();
        assert!(status.success());
        let destination = listed.join("destination");

        ApfsStrategy
            .copy_directory(
                &source,
                &destination,
                CopyMode::Filtered,
                &CopyFilter::default(),
            )
            .unwrap();

        assert!(has_access_list(&destination.join("nested/file.txt")).unwrap());
        assert!(!has_access_list(&source.join("nested/file.txt")).unwrap());
        assert!(plain_in(&source, &destination).is_empty());
    }

    #[test]
    fn a_locked_file_still_fails_the_copy_naming_it() {
        let temp = TempDir::new().unwrap();
        let source = temp.path().join("source");
        let destination = temp.path().join("destination");
        fs::create_dir_all(source.join("nested")).unwrap();
        let file = source.join("nested/locked.txt");
        fs::write(&file, "kept").unwrap();
        set_flags(&file, libc::UF_IMMUTABLE);

        let copied = ApfsStrategy.copy_directory(
            &source,
            &destination,
            CopyMode::Filtered,
            &CopyFilter::default(),
        );
        // lets TempDir remove both trees
        set_flags(&file, 0);
        let copy = destination.join("nested/locked.txt");
        if copy.exists() {
            set_flags(&copy, 0);
        }

        let error = copied.unwrap_err();
        assert!(
            matches!(&error, Error::Fs { path, .. } if *path == file),
            "{error}"
        );
    }
}
