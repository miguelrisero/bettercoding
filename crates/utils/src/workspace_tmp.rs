//! Workspace-owned short temporary directories. The root is fixed in production.
use std::{
    io,
    path::{Path, PathBuf},
};

use uuid::Uuid;

pub fn path(workspace_id: Uuid) -> PathBuf {
    path_in(Path::new("/tmp"), workspace_id)
}

fn path_in(root: &Path, workspace_id: Uuid) -> PathBuf {
    root.join(format!("bc-{}", workspace_id.simple()))
}

pub fn ensure(workspace_id: Uuid) -> io::Result<PathBuf> {
    ensure_in(Path::new("/tmp"), workspace_id)
}

pub fn validate(workspace_id: Uuid) -> io::Result<PathBuf> {
    validate_in(Path::new("/tmp"), workspace_id)
}

pub fn remove(workspace_id: Uuid) -> io::Result<()> {
    remove_in(Path::new("/tmp"), workspace_id)
}

#[cfg(unix)]
fn open_private(path: &Path) -> io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;

    use nix::libc;

    let directory = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    validate_metadata(&directory.metadata()?, nix::unistd::geteuid().as_raw())?;
    Ok(directory)
}

#[cfg(unix)]
fn validate_metadata(metadata: &std::fs::Metadata, owner: u32) -> io::Result<()> {
    use std::os::unix::fs::MetadataExt;

    if !metadata.is_dir() || metadata.uid() != owner || metadata.mode() & 0o7777 != 0o700 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "short temporary directory must be owned by the current user with mode 0700",
        ));
    }
    Ok(())
}

#[cfg(unix)]
fn ensure_in(root: &Path, workspace_id: Uuid) -> io::Result<PathBuf> {
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};

    use nix::libc;

    let path = path_in(root, workspace_id);
    match std::fs::DirBuilder::new().mode(0o700).create(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            // A /tmp sweep plus `mkdir -p` under umask 002 leaves an owned 0775 directory.
            let directory = std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&path)?;
            let metadata = directory.metadata()?;
            let (euid, egid) = (nix::unistd::geteuid(), nix::unistd::getegid());
            let facts = RepairFacts {
                is_dir: metadata.is_dir(),
                uid: metadata.uid(),
                euid: euid.as_raw(),
                mode: metadata.mode(),
                gid: metadata.gid(),
                egid: egid.as_raw(),
            };
            let lookup = || {
                let group = nix::unistd::Group::from_gid(egid).ok().flatten()?;
                let user = nix::unistd::User::from_uid(euid).ok().flatten()?;
                Some((group.mem, group.name, user.name))
            };
            if may_repair(&facts, lookup) {
                directory.set_permissions(std::fs::Permissions::from_mode(0o700))?;
            }
        }
        Err(error) => return Err(error),
    }
    validate_in(root, workspace_id)
}

#[cfg(unix)]
struct RepairFacts {
    is_dir: bool,
    uid: u32,
    euid: u32,
    mode: u32,
    gid: u32,
    egid: u32,
}

/// `lookup` returns the effective group's members and name and the user's name, or `None`
/// when a lookup fails. It runs only for a group-writable mode, so NSS stays off the 0700 path.
#[cfg(unix)]
fn may_repair(
    facts: &RepairFacts,
    lookup: impl FnOnce() -> Option<(Vec<String>, String, String)>,
) -> bool {
    let mode = facts.mode & 0o7777;
    if !facts.is_dir || facts.uid != facts.euid || mode == 0o700 || mode & 0o002 != 0 {
        return false;
    }
    // Only the user's own private group is trusted; any other member could plant content.
    // shortcut: accounts whose primary gid is egid and POSIX ACL named users are not checked; upgrade if hosts share primary groups or set ACLs on /tmp
    mode & 0o020 == 0
        || (facts.gid == facts.egid
            && matches!(lookup(), Some((members, group, user)) if members.is_empty() && group == user))
}

/// Validate under an explicit root so callers can use an isolated fixture.
#[cfg(unix)]
pub fn validate_in(root: &Path, workspace_id: Uuid) -> io::Result<PathBuf> {
    let path = path_in(root, workspace_id);
    open_private(&path)?;
    Ok(path)
}

#[cfg(target_os = "linux")]
fn open_directory_at(fd: std::os::fd::RawFd, name: &std::ffi::CStr) -> io::Result<std::fs::File> {
    use std::os::fd::FromRawFd;

    use nix::fcntl::{OFlag, OpenHow, ResolveFlag, openat2};

    let how = OpenHow::new()
        .flags(OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC)
        .resolve(
            ResolveFlag::RESOLVE_NO_XDEV
                | ResolveFlag::RESOLVE_NO_SYMLINKS
                | ResolveFlag::RESOLVE_BENEATH,
        );
    let child = openat2(fd, name, how).map_err(io::Error::from)?;
    Ok(unsafe { std::fs::File::from_raw_fd(child) })
}

#[cfg(target_os = "linux")]
fn remove_in(root: &Path, workspace_id: Uuid) -> io::Result<()> {
    use std::os::{fd::AsRawFd, unix::fs::MetadataExt};

    let path = path_in(root, workspace_id);
    let root = std::fs::File::open(root)?;
    let name = std::ffi::CString::new(format!("bc-{}", workspace_id.simple())).unwrap();
    let directory = match open_directory_at(root.as_raw_fd(), &name) {
        Ok(directory) => directory,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    validate_metadata(&directory.metadata()?, nix::unistd::geteuid().as_raw())?;
    remove_contents(directory.as_raw_fd(), 0)?;
    let current = std::fs::symlink_metadata(&path)?;
    let opened = directory.metadata()?;
    if current.dev() != opened.dev() || current.ino() != opened.ino() {
        return Err(io::Error::other(
            "short temporary directory changed during cleanup",
        ));
    }
    if unsafe { nix::libc::unlinkat(root.as_raw_fd(), name.as_ptr(), nix::libc::AT_REMOVEDIR) } != 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn remove_contents(fd: std::os::fd::RawFd, depth: usize) -> io::Result<()> {
    use std::{ffi::CStr, os::fd::AsRawFd};

    if depth >= 64 {
        return Err(io::Error::other(
            "short temporary cleanup exceeds the maximum depth",
        ));
    }

    use nix::libc;

    // fdopendir owns its duplicate. Relative operations pin traversal to the
    // opened directories; symlink replacements cannot redirect cleanup.
    let duplicate = unsafe { libc::dup(fd) };
    if duplicate < 0 {
        return Err(io::Error::last_os_error());
    }
    let entries = unsafe { libc::fdopendir(duplicate) };
    if entries.is_null() {
        let error = io::Error::last_os_error();
        unsafe { libc::close(duplicate) };
        return Err(error);
    }
    let result = (|| {
        loop {
            nix::errno::Errno::clear();
            let entry = unsafe { libc::readdir(entries) };
            if entry.is_null() {
                let error = nix::errno::Errno::last_raw();
                return if error == 0 {
                    Ok(())
                } else {
                    Err(io::Error::from_raw_os_error(error))
                };
            }
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
            if name.to_bytes() == b"." || name.to_bytes() == b".." {
                continue;
            }
            let flags = match open_directory_at(fd, name) {
                Ok(child) => {
                    remove_contents(child.as_raw_fd(), depth + 1)?;
                    libc::AT_REMOVEDIR
                }
                Err(error) => match error.raw_os_error() {
                    Some(libc::ENOTDIR | libc::ELOOP) => 0,
                    Some(libc::ENOENT) => continue,
                    _ => return Err(error),
                },
            };
            if unsafe { libc::unlinkat(fd, name.as_ptr(), flags) } != 0 {
                return Err(io::Error::last_os_error());
            }
        }
    })();
    unsafe { libc::closedir(entries) };
    result
}

#[cfg(not(unix))]
fn ensure_in(_root: &Path, _workspace_id: Uuid) -> io::Result<PathBuf> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "private short temporary directories require Unix",
    ))
}

#[cfg(not(unix))]
pub fn validate_in(root: &Path, workspace_id: Uuid) -> io::Result<PathBuf> {
    ensure_in(root, workspace_id)
}

#[cfg(not(target_os = "linux"))]
fn remove_in(_root: &Path, _workspace_id: Uuid) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "mount-safe short temporary cleanup requires Linux openat2",
    ))
}

#[cfg(all(test, unix))]
mod tests {
    #[cfg(target_os = "linux")]
    use std::os::unix::fs::symlink;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    use tempfile::TempDir;

    use super::*;

    #[test]
    fn stable_short_path_uses_the_full_workspace_uuid() {
        let id = Uuid::parse_str("01234567-89ab-cdef-0123-456789abcdef").unwrap();
        assert_eq!(
            path(id),
            PathBuf::from("/tmp/bc-0123456789abcdef0123456789abcdef")
        );
        assert_eq!(path(id).as_os_str().len(), 40);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn private_directory_reuse_preserves_contents_and_cleanup_is_bounded() {
        let root = TempDir::new().unwrap();
        let id = Uuid::new_v4();
        let owned = ensure_in(root.path(), id).unwrap();
        assert_eq!(std::fs::metadata(&owned).unwrap().mode() & 0o7777, 0o700);
        std::fs::create_dir(owned.join("nested")).unwrap();
        std::fs::write(owned.join("nested/active"), "keep").unwrap();
        assert_eq!(ensure_in(root.path(), id).unwrap(), owned);
        assert_eq!(
            std::fs::read_to_string(owned.join("nested/active")).unwrap(),
            "keep"
        );
        let other = ensure_in(root.path(), Uuid::new_v4()).unwrap();
        remove_in(root.path(), id).unwrap();
        remove_in(root.path(), id).unwrap();
        assert!(!owned.exists());
        assert!(other.is_dir());
    }

    #[test]
    fn discovery_requires_an_existing_private_directory() {
        let root = TempDir::new().unwrap();
        let id = Uuid::new_v4();
        assert!(validate_in(root.path(), id).is_err());
        assert!(!path_in(root.path(), id).exists());
        let owned = ensure_in(root.path(), id).unwrap();
        assert_eq!(validate_in(root.path(), id).unwrap(), owned);
        for mode in [0o755, 0o770, 0o1700] {
            std::fs::set_permissions(&owned, std::fs::Permissions::from_mode(mode)).unwrap();
            assert!(validate_in(root.path(), id).is_err());
            assert!(remove_in(root.path(), id).is_err());
            assert_eq!(std::fs::metadata(&owned).unwrap().mode() & 0o7777, mode);
        }
    }

    fn facts(mode: u32) -> RepairFacts {
        RepairFacts {
            is_dir: true,
            uid: 1000,
            euid: 1000,
            mode,
            gid: 1000,
            egid: 1000,
        }
    }

    #[test]
    fn repair_requires_the_users_private_group_for_group_write() {
        let found = |members: &[&str], group: &str, user: &str| {
            let members = members.iter().map(|member| member.to_string()).collect();
            Some((members, group.to_string(), user.to_string()))
        };
        assert!(may_repair(&facts(0o40775), || found(&[], "alice", "alice")));
        let repaired: Vec<&str> = [
            ("group member", found(&["other"], "alice", "alice")),
            ("group name differs", found(&[], "users", "alice")),
            ("lookup failure", None),
        ]
        .into_iter()
        .filter(|(_, result)| may_repair(&facts(0o40775), || result.clone()))
        .map(|(case, _)| case)
        .collect();
        assert!(repaired.is_empty(), "repaired: {repaired:?}");
        assert!(!may_repair(
            &RepairFacts {
                gid: 1001,
                ..facts(0o40775)
            },
            || found(&[], "alice", "alice")
        ));
    }

    #[test]
    fn repair_runs_lookups_only_for_group_write() {
        let no_lookup = || -> Option<(Vec<String>, String, String)> { panic!("lookup ran") };
        assert!(!may_repair(&facts(0o40700), no_lookup));
        assert!(may_repair(&facts(0o40755), no_lookup));
        assert!(!may_repair(&facts(0o40757), no_lookup));
        assert!(!may_repair(
            &RepairFacts {
                is_dir: false,
                ..facts(0o40755)
            },
            no_lookup
        ));
        assert!(!may_repair(
            &RepairFacts {
                uid: 1001,
                ..facts(0o40755)
            },
            no_lookup
        ));
    }

    #[test]
    fn ensure_repairs_the_mode_of_an_owned_directory() {
        let egid = nix::unistd::getegid();
        let group = nix::unistd::Group::from_gid(egid).ok().flatten();
        let user = nix::unistd::User::from_uid(nix::unistd::geteuid())
            .ok()
            .flatten();
        let mut modes = vec![0o755];
        match (group, user) {
            (Some(group), Some(user)) if group.mem.is_empty() && group.name == user.name => {
                modes.push(0o775)
            }
            _ => eprintln!("skipped 0775: the effective group is not the user's private group"),
        }
        let root = TempDir::new().unwrap();
        for mode in modes {
            let id = Uuid::new_v4();
            let owned = path_in(root.path(), id);
            std::fs::create_dir(&owned).unwrap();
            std::fs::set_permissions(&owned, std::fs::Permissions::from_mode(mode)).unwrap();
            assert_eq!(std::fs::metadata(&owned).unwrap().gid(), egid.as_raw());
            assert_eq!(ensure_in(root.path(), id).unwrap(), owned);
            assert_eq!(std::fs::metadata(&owned).unwrap().mode() & 0o7777, 0o700);
        }
    }

    #[test]
    fn ensure_refuses_an_other_writable_directory() {
        let root = TempDir::new().unwrap();
        for mode in [0o777, 0o757] {
            let id = Uuid::new_v4();
            let owned = path_in(root.path(), id);
            std::fs::create_dir(&owned).unwrap();
            std::fs::set_permissions(&owned, std::fs::Permissions::from_mode(mode)).unwrap();
            assert!(ensure_in(root.path(), id).is_err());
            assert_eq!(std::fs::metadata(&owned).unwrap().mode() & 0o7777, mode);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn ensure_refuses_a_directory_writable_by_a_shared_group() {
        let egid = nix::unistd::getegid();
        let Some(shared) = nix::unistd::getgroups()
            .unwrap()
            .into_iter()
            .find(|gid| *gid != egid)
        else {
            eprintln!("skipped: the user has no supplementary group other than the effective gid");
            return;
        };
        let root = TempDir::new().unwrap();
        let id = Uuid::new_v4();
        let owned = path_in(root.path(), id);
        std::fs::create_dir(&owned).unwrap();
        if let Err(error) = nix::unistd::chown(&owned, None, Some(shared)) {
            eprintln!("skipped: cannot change the directory to a supplementary group: {error}");
            return;
        }
        std::fs::set_permissions(&owned, std::fs::Permissions::from_mode(0o770)).unwrap();
        assert!(ensure_in(root.path(), id).is_err());
        assert_eq!(std::fs::metadata(&owned).unwrap().mode() & 0o7777, 0o770);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn ensure_refuses_a_symlink_and_keeps_the_target_mode() {
        let root = TempDir::new().unwrap();
        let id = Uuid::new_v4();
        let external = root.path().join("external");
        std::fs::create_dir(&external).unwrap();
        std::fs::set_permissions(&external, std::fs::Permissions::from_mode(0o775)).unwrap();
        symlink(&external, path_in(root.path(), id)).unwrap();
        assert!(ensure_in(root.path(), id).is_err());
        assert_eq!(std::fs::metadata(&external).unwrap().mode() & 0o7777, 0o775);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn safe_opener_refuses_a_known_mount_boundary() {
        use std::os::fd::AsRawFd;
        let root = std::fs::File::open("/").unwrap();
        let error = open_directory_at(root.as_raw_fd(), c"proc").unwrap_err();
        assert_eq!(error.raw_os_error(), Some(nix::libc::EXDEV));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cleanup_refuses_excessive_depth_and_preserves_the_leaf() {
        let root = TempDir::new().unwrap();
        let id = Uuid::new_v4();
        let owned = ensure_in(root.path(), id).unwrap();
        let mut nested = owned.clone();
        for _ in 0..65 {
            nested.push("d");
            std::fs::create_dir(&nested).unwrap();
        }
        std::fs::write(nested.join("keep"), "protected").unwrap();
        assert!(remove_in(root.path(), id).is_err());
        assert_eq!(
            std::fs::read_to_string(nested.join("keep")).unwrap(),
            "protected"
        );
    }

    #[test]
    fn ownership_validation_refuses_a_different_owner() {
        let root = TempDir::new().unwrap();
        let id = Uuid::new_v4();
        let directory = ensure_in(root.path(), id).unwrap();
        let metadata = std::fs::metadata(directory).unwrap();
        assert!(validate_metadata(&metadata, metadata.uid().wrapping_add(1)).is_err());
        assert!(validate_metadata(&metadata, metadata.uid()).is_ok());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn collisions_and_external_symlink_targets_remain_untouched() {
        let root = TempDir::new().unwrap();
        let id = Uuid::new_v4();
        let owned = path_in(root.path(), id);
        let external = root.path().join("external");
        std::fs::create_dir(&external).unwrap();
        std::fs::write(external.join("keep"), "protected").unwrap();
        symlink(&external, &owned).unwrap();
        assert!(ensure_in(root.path(), id).is_err());
        assert!(validate_in(root.path(), id).is_err());
        assert!(remove_in(root.path(), id).is_err());
        assert_eq!(
            std::fs::read_to_string(external.join("keep")).unwrap(),
            "protected"
        );
        assert!(std::fs::symlink_metadata(&owned).unwrap().is_symlink());

        let file_id = Uuid::new_v4();
        let file = path_in(root.path(), file_id);
        std::fs::write(&file, "protected").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o664)).unwrap();
        assert!(ensure_in(root.path(), file_id).is_err());
        assert!(remove_in(root.path(), file_id).is_err());
        assert_eq!(std::fs::metadata(&file).unwrap().mode() & 0o7777, 0o664);
        assert_eq!(std::fs::read_to_string(file).unwrap(), "protected");

        let directory_id = Uuid::new_v4();
        let directory = ensure_in(root.path(), directory_id).unwrap();
        symlink(&external, directory.join("link")).unwrap();
        remove_in(root.path(), directory_id).unwrap();
        assert_eq!(
            std::fs::read_to_string(external.join("keep")).unwrap(),
            "protected"
        );
    }
}
