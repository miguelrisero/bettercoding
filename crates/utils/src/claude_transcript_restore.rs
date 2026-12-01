//! Linux transcript restore and conversation locks shared with the compression worker.

use std::{
    ffi::OsStr,
    fs::{self, File},
    io::{self, Read, Seek},
    os::{
        fd::{AsRawFd, FromRawFd},
        unix::process::CommandExt,
    },
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    time::Instant,
};

use nix::{
    NixPath,
    errno::Errno,
    fcntl::{AtFlags, Flock, FlockArg, OFlag, openat, renameat},
    libc,
    sys::{
        stat::{FileStat, Mode, SFlag, fchmod, fstat, fstatat, futimens, major, minor, mkdirat},
        time::TimeSpec,
    },
    unistd::{Gid, Uid, UnlinkatFlags, fchown, linkat, unlinkat},
};
use sha2::{Digest, Sha256};
use uuid::Uuid;

pub const LOCK_DIR: &str = ".bettercoding-locks";

pub fn claude_config_dir(home: &Path, config_dir: Option<&Path>, cwd: &Path) -> PathBuf {
    config_dir
        .filter(|path| !path.as_os_str().is_empty())
        .map_or_else(|| home.join(".claude"), |path| cwd.join(path))
}
const RECORD_LIMIT: u64 = 4096;
const DIRECTORY: OFlag = OFlag::O_DIRECTORY;
const SAFE_READ: OFlag = OFlag::O_RDONLY.union(OFlag::O_NOATIME);

#[derive(Debug, thiserror::Error)]
pub enum RestoreError {
    #[error("Claude projects directory is absent")]
    NoStore,
    #[error("transcript restore was cancelled")]
    Cancelled,
    #[error("transcript restore deadline expired")]
    TimedOut,
    #[error("conversation lock is busy ({})", holder_message(.holder_pids))]
    Busy { holder_pids: Vec<u32> },
    #[error("{0}")]
    Refused(&'static str),
    #[error("{operation}: {source}")]
    Io {
        operation: &'static str,
        source: io::Error,
    },
}

fn holder_message(pids: &[u32]) -> String {
    if pids.is_empty() {
        "holder PIDs unavailable".into()
    } else {
        format!(
            "holder PIDs: {}",
            pids.iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        )
    }
}

type Result<T> = std::result::Result<T, RestoreError>;

trait Context<T> {
    fn at(self, operation: &'static str) -> Result<T>;
}

impl<T, E: Into<io::Error>> Context<T> for std::result::Result<T, E> {
    fn at(self, operation: &'static str) -> Result<T> {
        self.map_err(|error| RestoreError::Io {
            operation,
            source: error.into(),
        })
    }
}

/// Holds the exclusive lock until dropped. Keep it alive through the child launch and exit.
#[derive(Debug)]
pub struct ConversationLock {
    configured_projects: PathBuf,
    projects_path: PathBuf,
    projects: File,
    lock_dir: File,
    lock: Flock<File>,
    lock_name: String,
    slug: String,
    uid: u32,
    names: [String; 3],
}

impl ConversationLock {
    /// Try to acquire the conversation lock for the effective user without waiting.
    pub fn try_acquire_for_current_user(
        home: &Path,
        config_dir: Option<&Path>,
        cwd: &Path,
        native_id: &str,
    ) -> Result<Self> {
        Self::acquire(
            home,
            config_dir,
            cwd,
            native_id,
            nix::unistd::geteuid().as_raw(),
        )
    }

    /// Pass the effective home, config directory, and working directory of the Claude child.
    pub fn acquire(
        home: &Path,
        config_dir: Option<&Path>,
        cwd: &Path,
        native_id: &str,
        expected_uid: u32,
    ) -> Result<Self> {
        if !canonical_uuid(native_id) {
            return Err(RestoreError::Refused(
                "conversation ID must be a canonical lowercase UUID",
            ));
        }
        if !cwd.is_absolute() {
            return Err(RestoreError::Refused(
                "Claude working directory must be absolute",
            ));
        }
        let config = claude_config_dir(home, config_dir, cwd);
        if !config.is_absolute() {
            return Err(RestoreError::Refused(
                "Claude config directory must resolve to an absolute path",
            ));
        }
        let configured_projects = config.join("projects");
        let projects_path = resolve_projects(&configured_projects)?;
        let projects = open_absolute_dir(&projects_path).at("open Claude projects directory")?;
        let projects_info = fstat(projects.as_raw_fd()).at("inspect Claude projects directory")?;
        if others_can_write(&projects_info, expected_uid) {
            return Err(RestoreError::Refused(
                "Claude projects directory allows writes by other users",
            ));
        }
        // Inspect by name first: a foreign mode-0700 directory can deny open.
        let lock_dir_info = match entry(&projects, LOCK_DIR).at("inspect lock directory")? {
            None if projects_info.st_uid == expected_uid => {
                match mkdirat(
                    Some(projects.as_raw_fd()),
                    LOCK_DIR,
                    Mode::from_bits_truncate(0o700),
                ) {
                    Ok(()) | Err(Errno::EEXIST) => (),
                    err => err.at("create lock directory")?,
                }
                entry(&projects, LOCK_DIR).at("inspect new lock directory")?
            }
            info => info,
        };
        if lock_dir_info.is_some_and(|info| info.st_uid != expected_uid) {
            return Err(RestoreError::Refused(
                "lock directory belongs to another user",
            ));
        }
        if projects_info.st_uid != expected_uid {
            return Err(RestoreError::Refused(
                "Claude projects directory belongs to another user",
            ));
        }
        let Some(lock_dir_info) =
            lock_dir_info.filter(|info| info.st_mode == (libc::S_IFDIR | 0o700))
        else {
            return Err(RestoreError::Refused(
                "lock directory must be a real directory with mode 0700",
            ));
        };
        let lock_dir =
            open_file(Some(&projects), LOCK_DIR, DIRECTORY, 0).at("open lock directory")?;
        let opened = fstat(lock_dir.as_raw_fd()).at("inspect opened lock directory")?;
        if identity(&opened) != identity(&lock_dir_info)
            || opened.st_uid != expected_uid
            || opened.st_mode != lock_dir_info.st_mode
        {
            return Err(RestoreError::Refused("lock directory changed during open"));
        }
        let lock_name = format!("{native_id}.lock");
        let lock = match open_file(
            Some(&lock_dir),
            lock_name.as_str(),
            OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_RDWR,
            0o600,
        ) {
            Err(Errno::EEXIST) => open_file(Some(&lock_dir), lock_name.as_str(), OFlag::O_RDWR, 0),
            other => other,
        }
        .at("open conversation lock")?;
        let info = fstat(lock.as_raw_fd()).at("inspect conversation lock")?;
        if !safe_file(&info, expected_uid) || info.st_mode & 0o7777 != 0o600 {
            return Err(RestoreError::Refused(
                "unsafe conversation lock: require a same-owner single-link regular file with mode 0600",
            ));
        }
        let lock = match Flock::lock(lock, FlockArg::LockExclusiveNonblock) {
            Ok(lock) => lock,
            Err((_, Errno::EWOULDBLOCK)) => {
                return Err(RestoreError::Busy {
                    holder_pids: holder_pids(&info),
                });
            }
            Err((_, error)) => return Err(error).at("take conversation lock"),
        };
        let guard = Self {
            configured_projects,
            projects_path,
            projects,
            lock_dir,
            lock,
            lock_name,
            uid: expected_uid,
            slug: cwd
                .to_string_lossy()
                .chars()
                .map(|c| {
                    if c.is_ascii_alphanumeric() || c == '-' {
                        c
                    } else {
                        '-'
                    }
                })
                .collect(),
            names: [
                format!("{native_id}.jsonl"),
                format!("{native_id}.jsonl.zst"),
                format!("{native_id}.jsonl.zst.meta"),
            ],
        };
        guard.check_lock()?;
        Ok(guard)
    }

    /// Check the transcript and restore a complete archive pair when necessary.
    /// The inventory hint, if present, is an absolute path to the UUID's `.jsonl`.
    pub fn prepare(&self, inventory_hint: Option<&Path>, decoder: &Path) -> Result<()> {
        self.prepare_cancellable(
            inventory_hint,
            decoder,
            &tokio_util::sync::CancellationToken::new(),
        )
    }

    pub fn prepare_cancellable(
        &self,
        inventory_hint: Option<&Path>,
        decoder: &Path,
        cancel: &tokio_util::sync::CancellationToken,
    ) -> Result<()> {
        self.prepare_before(inventory_hint, decoder, cancel, None)
    }

    pub fn prepare_before(
        &self,
        inventory_hint: Option<&Path>,
        decoder: &Path,
        cancel: &tokio_util::sync::CancellationToken,
        deadline: Option<Instant>,
    ) -> Result<()> {
        self.prepare_with_decoder(inventory_hint, || decoder.to_owned(), cancel, deadline)
    }

    pub fn prepare_with_decoder(
        &self,
        inventory_hint: Option<&Path>,
        decoder: impl FnOnce() -> PathBuf,
        cancel: &tokio_util::sync::CancellationToken,
        deadline: Option<Instant>,
    ) -> Result<()> {
        self.prepare_with_cancel(
            inventory_hint,
            decoder,
            || {},
            File::sync_all,
            cancel,
            deadline,
        )
    }

    /// Open an existing, safe transcript for append without restoring or cleaning recovery files.
    pub fn open_for_append(&self, inventory_hint: Option<&Path>) -> Result<Option<File>> {
        let Some((name, project)) = self.locate(inventory_hint)? else {
            return Ok(None);
        };
        let file = self.open_entry(&project, &self.names[0], OFlag::O_WRONLY | OFlag::O_APPEND)?;
        self.check_project(&name, &project)?;
        if let Some(file) = &file {
            check_entry(&project, &self.names[0], file)?;
        }
        Ok(file)
    }

    fn check_lock(&self) -> Result<()> {
        if self
            .configured_projects
            .canonicalize()
            .at("recheck effective Claude projects directory")?
            != self.projects_path
        {
            return Err(RestoreError::Refused(
                "effective Claude projects directory changed during lock use",
            ));
        }
        let current =
            open_absolute_dir(&self.projects_path).at("reopen Claude projects directory")?;
        let actual = fstat(current.as_raw_fd()).at("inspect Claude projects directory")?;
        let expected =
            fstat(self.projects.as_raw_fd()).at("inspect locked Claude projects directory")?;
        if identity(&actual) != identity(&expected)
            || actual.st_uid != self.uid
            || others_can_write(&actual, self.uid)
        {
            return Err(RestoreError::Refused(
                "Claude projects directory changed during lock acquisition or use",
            ));
        }
        let directory = entry(&self.projects, LOCK_DIR).at("recheck lock directory")?;
        let expected = fstat(self.lock_dir.as_raw_fd()).at("inspect locked directory")?;
        let file =
            entry(&self.lock_dir, self.lock_name.as_str()).at("recheck conversation lock")?;
        let locked = fstat(self.lock.as_raw_fd()).at("inspect locked conversation")?;
        if !directory.is_some_and(|info| {
            identity(&info) == identity(&expected)
                && info.st_uid == self.uid
                && info.st_mode & 0o7777 == 0o700
        }) || !file.is_some_and(|info| {
            identity(&info) == identity(&locked)
                && safe_file(&info, self.uid)
                && info.st_mode & 0o7777 == 0o600
        }) {
            return Err(RestoreError::Refused(
                "conversation lock path changed during lock acquisition or use",
            ));
        }
        Ok(())
    }

    fn locate(&self, hint: Option<&Path>) -> Result<Option<(PathBuf, File)>> {
        self.check_lock()?;
        let mut found = None;
        if let Some(name) = hint.map(|path| self.hint_directory(path)).transpose()?
            && let Some(project) = self.find_in(name.as_os_str())?
        {
            found = Some((name, project));
        }
        if found.is_none() {
            match self.find_in(OsStr::new(&self.slug)) {
                Ok(Some(project)) => found = Some((PathBuf::from(&self.slug), project)),
                Ok(None) => (),
                Err(RestoreError::Io { source, .. })
                    if source.raw_os_error() == Some(libc::ENAMETOOLONG) => {}
                Err(error) => return Err(error),
            }
        }
        for dirent in fs::read_dir(proc_fd(&self.projects)).at("scan Claude projects directory")? {
            let dirent = dirent.at("read Claude project directory entry")?;
            let name = dirent.file_name();
            if name == LOCK_DIR
                || !dirent
                    .file_type()
                    .at("inspect Claude project directory entry")?
                    .is_dir()
                || found
                    .as_ref()
                    .is_some_and(|(path, _)| path.as_os_str() == name)
            {
                continue;
            }
            if let Some(project) = self.find_in(&name)? {
                if found.is_some() {
                    return Err(RestoreError::Refused(
                        "conversation UUID appears in multiple project directories",
                    ));
                }
                found = Some((PathBuf::from(name), project));
            }
        }
        Ok(found)
    }

    fn hint_directory(&self, path: &Path) -> Result<PathBuf> {
        let directory = path
            .parent()
            .filter(|_| path.is_absolute() && path.file_name() == Some(self.names[0].as_ref()))
            .ok_or(RestoreError::Refused(
                "inventory hint does not name the requested transcript",
            ))?;
        let store = directory.parent().ok_or(RestoreError::Refused(
            "inventory hint has no projects store",
        ))?;
        let name = directory
            .file_name()
            .filter(|name| *name != LOCK_DIR)
            .ok_or(RestoreError::Refused(
                "inventory hint must name an immediate project directory",
            ))?;
        if store.canonicalize().at("verify inventory projects store")? != self.projects_path {
            return Err(RestoreError::Refused(
                "inventory hint conflicts with the effective Claude projects store",
            ));
        }
        Ok(name.into())
    }

    fn find_in(&self, name: &OsStr) -> Result<Option<File>> {
        let project = match open_file(Some(&self.projects), name, DIRECTORY, 0) {
            Err(Errno::ENOENT) => return Ok(None),
            result => result.at("open Claude project directory without following links")?,
        };
        for name in &self.names {
            if entry(&project, name.as_str())
                .at("inspect transcript path")?
                .is_some()
            {
                let info = fstat(project.as_raw_fd()).at("inspect Claude project directory")?;
                if info.st_uid != self.uid || others_can_write(&info, self.uid) {
                    return Err(RestoreError::Refused(
                        "unsafe Claude project directory owner or mode",
                    ));
                }
                return Ok(Some(project));
            }
        }
        Ok(None)
    }

    fn open_entry(&self, project: &File, name: &str, flags: OFlag) -> Result<Option<File>> {
        let Some(info) = entry(project, name).at("inspect transcript or recovery file")? else {
            return Ok(None);
        };
        // Recovery files keep the strict rule; only the transcript takes the private-group rule.
        let safe = if name == self.names[0] {
            safe_transcript
        } else {
            safe_file
        };
        if !safe(&info, self.uid) {
            return Err(RestoreError::Refused(
                "unsafe transcript or recovery file type, owner, mode, or link count",
            ));
        }
        let file =
            open_file(Some(project), name, flags, 0).at("open transcript or recovery file")?;
        let opened = fstat(file.as_raw_fd()).at("inspect opened transcript or recovery file")?;
        if !safe(&opened, self.uid) || identity(&info) != identity(&opened) {
            return Err(RestoreError::Refused(
                "transcript or recovery file changed during open",
            ));
        }
        Ok(Some(file))
    }

    fn check_project(&self, name: &Path, project: &File) -> Result<()> {
        self.check_lock()?;
        let expected = fstat(project.as_raw_fd()).at("inspect opened project directory")?;
        if !entry(&self.projects, name)
            .at("recheck project directory")?
            .is_some_and(|info| {
                identity(&info) == identity(&expected)
                    && info.st_uid == self.uid
                    && !others_can_write(&info, self.uid)
            })
        {
            return Err(RestoreError::Refused(
                "Claude project directory changed during restore",
            ));
        }
        Ok(())
    }

    #[cfg(test)]
    fn prepare_with(
        &self,
        hint: Option<&Path>,
        decoder: &Path,
        before_final_check: impl FnOnce(),
        sync_dir: impl Fn(&File) -> io::Result<()>,
    ) -> Result<()> {
        self.prepare_with_cancel(
            hint,
            || decoder.to_owned(),
            before_final_check,
            sync_dir,
            &tokio_util::sync::CancellationToken::new(),
            None,
        )
    }

    fn prepare_with_cancel(
        &self,
        hint: Option<&Path>,
        decoder: impl FnOnce() -> PathBuf,
        before_final_check: impl FnOnce(),
        sync_dir: impl Fn(&File) -> io::Result<()>,
        cancel: &tokio_util::sync::CancellationToken,
        deadline: Option<Instant>,
    ) -> Result<()> {
        check_restore_stop(cancel, deadline)?;
        let Some((project_name, project)) = self.locate(hint)? else {
            return Ok(());
        };
        let [source_name, archive_name, record_name] = self.names.each_ref().map(String::as_str);
        let source = self.open_entry(&project, source_name, SAFE_READ)?;
        let archive = self.open_entry(&project, archive_name, SAFE_READ)?;
        let record = self.open_entry(&project, record_name, SAFE_READ)?;
        let archive_present = archive.is_some();
        let (archive, record) = match (source, archive, record) {
            (None, None, None) => return Ok(()),
            (Some(source), None, None) => {
                self.check_project(&project_name, &project)?;
                return check_entry(&project, source_name, &source);
            }
            (None, None, Some(_)) | (None, Some(_), None) => {
                return Err(RestoreError::Refused("incomplete transcript archive pair"));
            }
            (Some(source), Some(_), None) | (Some(source), None, Some(_)) => {
                let name = if archive_present {
                    archive_name
                } else {
                    record_name
                };
                let source_info =
                    fstat(source.as_raw_fd()).at("inspect transcript beside lone recovery file")?;
                tracing::warn!(
                    recovery_file = name,
                    "lone transcript recovery file beside the transcript"
                );
                before_final_check();
                self.check_project(&project_name, &project)?;
                return check_unchanged(&project, source_name, &source_info);
            }
            (Some(source), Some(_), Some(record)) => {
                let metadata = Record::read(&record, self.uid, source_name)?;
                let source_info =
                    fstat(source.as_raw_fd()).at("inspect transcript before prefix check")?;
                metadata.verify_prefix(&source)?;
                before_final_check();
                self.check_project(&project_name, &project)?;
                let current =
                    fstat(source.as_raw_fd()).at("inspect transcript after prefix check")?;
                if !unchanged(&current, &source_info) {
                    return Err(RestoreError::Refused(
                        "transcript changed during prefix check",
                    ));
                }
                return check_unchanged(&project, source_name, &source_info);
            }
            (None, Some(archive), Some(record)) => (archive, record),
        };
        let archive_info = fstat(archive.as_raw_fd()).at("inspect archive before decoding")?;
        let record_info =
            fstat(record.as_raw_fd()).at("inspect recovery record before decoding")?;
        let metadata = Record::read(&record, self.uid, source_name)?;
        let mut temporary = decode(
            &decoder(),
            &archive,
            &project,
            metadata.bytes,
            cancel,
            deadline,
        )?;
        temporary.rewind().at("rewind decoded transcript")?;
        metadata.verify_prefix(&temporary)?;
        metadata.apply(&temporary)?;
        temporary.sync_all().at("sync restored transcript")?;
        let restored = fstat(temporary.as_raw_fd()).at("inspect verified restore")?;
        before_final_check();
        self.check_project(&project_name, &project)?;
        check_unchanged(&project, archive_name, &archive_info)?;
        check_unchanged(&project, record_name, &record_info)?;
        check_restore_stop(cancel, deadline)?;
        match linkat(
            None,
            proc_fd(&temporary).as_path(),
            Some(project.as_raw_fd()),
            Path::new(source_name),
            AtFlags::AT_SYMLINK_FOLLOW,
        ) {
            Err(Errno::EEXIST) => {
                return Err(RestoreError::Refused("restore destination already exists"));
            }
            result => result.at("publish restored transcript")?,
        }
        sync_dir(&project).at("sync transcript publication")?;
        cleanup(
            &project,
            &[(archive_name, &archive_info), (record_name, &record_info)],
            || self.check_cleanup_source(&project_name, &project, &restored),
            sync_dir,
        )
    }

    fn check_cleanup_source(&self, name: &Path, project: &File, expected: &FileStat) -> Result<()> {
        self.check_project(name, project)?;
        if entry(project, self.names[0].as_str())
            .at("recheck transcript before cleanup")?
            .is_some_and(|info| {
                identity(&info) == identity(expected)
                    && safe_transcript(&info, self.uid)
                    && info.st_size == expected.st_size
                    && (info.st_mtime, info.st_mtime_nsec)
                        == (expected.st_mtime, expected.st_mtime_nsec)
            })
        {
            Ok(())
        } else {
            Err(RestoreError::Refused(
                "transcript changed before recovery cleanup",
            ))
        }
    }
}

fn canonical_uuid(value: &str) -> bool {
    Uuid::parse_str(value).is_ok_and(|id| id.hyphenated().to_string() == value)
}

/// Whether any immediate project directory holds an archive or recovery record for `native_id`.
pub fn recovery_files_present(
    home: &Path,
    config_dir: Option<&Path>,
    cwd: &Path,
    native_id: &str,
) -> Result<bool> {
    if !canonical_uuid(native_id) {
        return Err(RestoreError::Refused(
            "conversation ID must be a canonical lowercase UUID",
        ));
    }
    let projects = match claude_config_dir(home, config_dir, cwd)
        .join("projects")
        .canonicalize()
    {
        Ok(projects) => projects,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).at("resolve Claude projects directory"),
    };
    let names = [
        format!("{native_id}.jsonl.zst"),
        format!("{native_id}.jsonl.zst.meta"),
    ];
    for dirent in fs::read_dir(projects).at("scan Claude projects directory")? {
        let dirent = dirent.at("read Claude project directory entry")?;
        if dirent.file_name() == LOCK_DIR
            || !dirent
                .file_type()
                .at("inspect Claude project directory entry")?
                .is_dir()
        {
            continue;
        }
        for name in &names {
            match dirent.path().join(name).symlink_metadata() {
                Ok(_) => return Ok(true),
                Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                Err(error) => return Err(error).at("inspect Claude recovery file"),
            }
        }
    }
    Ok(false)
}

/// [`recovery_files_present`] in this process's store: a non-empty `CLAUDE_CONFIG_DIR`, else
/// `$HOME/.claude`. A resume ID that is not a UUID names no archive.
pub fn process_recovery_files_present(cwd: &Path, native_id: &str) -> Result<bool> {
    // Claude names the transcript after the canonical form of its UUID.
    let Ok(native_id) = Uuid::parse_str(native_id).map(|id| id.hyphenated().to_string()) else {
        return Ok(false);
    };
    let config_dir = std::env::var_os("CLAUDE_CONFIG_DIR").filter(|path| !path.is_empty());
    let home = dirs::home_dir();
    if home.is_none() && config_dir.is_none() {
        return Err(RestoreError::Refused(
            "neither a home directory nor CLAUDE_CONFIG_DIR names the Claude store",
        ));
    }
    // claude_config_dir reads the home directory only when no override is set.
    recovery_files_present(
        &home.unwrap_or_default(),
        config_dir.as_deref().map(Path::new),
        cwd,
        &native_id,
    )
}

fn proc_fd(file: &File) -> PathBuf {
    format!("/proc/self/fd/{}", file.as_raw_fd()).into()
}

fn open_file<P: ?Sized + NixPath>(
    dir: Option<&File>,
    path: &P,
    flags: OFlag,
    mode: u32,
) -> nix::Result<File> {
    let fd = openat(
        dir.map(AsRawFd::as_raw_fd),
        path,
        flags | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK,
        Mode::from_bits_truncate(mode),
    )?;
    // openat returns a new owned descriptor on success.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Publish a title sidecar without following links or opening an existing file for writing.
pub fn write_title_sidecar(transcript: &Path, payload: &[u8]) -> Result<()> {
    let project_path = transcript
        .parent()
        .filter(|path| path.is_absolute())
        .ok_or(RestoreError::Refused("invalid title project path"))?;
    let name = transcript
        .file_name()
        .and_then(OsStr::to_str)
        .and_then(|name| name.strip_suffix(".jsonl"))
        .filter(|name| !matches!(*name, "" | "." | ".."))
        .ok_or(RestoreError::Refused(
            "invalid title sidecar directory name",
        ))?;
    let uid = nix::unistd::geteuid().as_raw();
    let project = open_absolute_dir(project_path).at("open title project directory")?;
    let info = fstat(project.as_raw_fd()).at("inspect title project directory")?;
    if info.st_uid != uid || others_can_write(&info, uid) {
        return Err(RestoreError::Refused(
            "unsafe title project directory owner or mode",
        ));
    }
    match mkdirat(Some(project.as_raw_fd()), name, Mode::S_IRWXU) {
        Ok(()) | Err(Errno::EEXIST) => (),
        result => result.at("create title sidecar directory")?,
    }
    let dir = open_file(Some(&project), name, DIRECTORY, 0).at("open title sidecar directory")?;
    let fd = dir.as_raw_fd();
    let info = fstat(fd).at("inspect title sidecar directory")?;
    if info.st_uid != uid || info.st_mode & 0o022 != 0 {
        return Err(RestoreError::Refused(
            "unsafe title sidecar directory owner or mode",
        ));
    }

    let temp = format!("custom-title.json.{}.tmp", Uuid::new_v4());
    publish_title_sidecar(&dir, &temp, payload)
}

fn publish_title_sidecar(dir: &File, temp: &str, payload: &[u8]) -> Result<()> {
    use std::io::Write;

    let fd = dir.as_raw_fd();
    let mut file = open_file(
        Some(dir),
        temp,
        OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL,
        0o600,
    )
    .at("create exclusive title sidecar temp file")?;
    let result = (|| {
        fchmod(file.as_raw_fd(), Mode::S_IRUSR | Mode::S_IWUSR).at("set title sidecar mode")?;
        file.write_all(payload).at("write title sidecar")?;
        renameat(Some(fd), temp, Some(fd), "custom-title.json").at("publish title sidecar")
    })();
    if result.is_err() {
        let _ = unlinkat(Some(fd), temp, UnlinkatFlags::NoRemoveDir);
    }
    result
}

fn resolve_projects(path: &Path) -> Result<PathBuf> {
    match path.canonicalize() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            for ancestor in path.ancestors() {
                match ancestor.symlink_metadata() {
                    Ok(info) if info.is_dir() => return Err(RestoreError::NoStore),
                    Ok(info) if info.is_symlink() && ancestor != path => {
                        if fs::metadata(ancestor)
                            .at("resolve Claude config directory alias")?
                            .is_dir()
                        {
                            return Err(RestoreError::NoStore);
                        }
                        return Err(RestoreError::Refused("unsafe Claude projects path"));
                    }
                    Ok(_) => return Err(RestoreError::Refused("unsafe Claude projects path")),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => (),
                    Err(error) => return Err(error).at("inspect Claude projects path"),
                }
            }
            Err(error).at("resolve Claude projects directory")
        }
        result => result.at("resolve Claude projects directory"),
    }
}

fn open_absolute_dir(path: &Path) -> nix::Result<File> {
    let mut dir = open_file(None, "/", DIRECTORY, 0)?;
    for component in path.components().skip(1) {
        let Component::Normal(name) = component else {
            return Err(Errno::EINVAL);
        };
        dir = open_file(Some(&dir), name, DIRECTORY, 0)?;
    }
    Ok(dir)
}

fn entry<P: ?Sized + NixPath>(dir: &File, name: &P) -> nix::Result<Option<FileStat>> {
    match fstatat(Some(dir.as_raw_fd()), name, AtFlags::AT_SYMLINK_NOFOLLOW) {
        Ok(info) => Ok(Some(info)),
        Err(Errno::ENOENT) => Ok(None),
        Err(error) => Err(error),
    }
}

fn identity(stat: &FileStat) -> (libc::dev_t, libc::ino_t) {
    (stat.st_dev, stat.st_ino)
}

fn safe_file(stat: &FileStat, uid: u32) -> bool {
    SFlag::from_bits_truncate(stat.st_mode) == SFlag::S_IFREG
        && stat.st_nlink == 1
        && stat.st_uid == uid
        && stat.st_mode & 0o7022 == 0
}

/// Like `safe_file`, but a transcript may be group-writable in the owner's private group.
fn safe_transcript(stat: &FileStat, uid: u32) -> bool {
    SFlag::from_bits_truncate(stat.st_mode) == SFlag::S_IFREG
        && stat.st_nlink == 1
        && stat.st_uid == uid
        && stat.st_mode & 0o7000 == 0
        && !others_can_write(stat, uid)
}

/// World write never passes; group write passes only in the owner's private group, without special bits.
fn others_can_write(stat: &FileStat, uid: u32) -> bool {
    stat.st_mode & 0o002 != 0
        || (stat.st_mode & 0o020 != 0
            && (stat.st_mode & 0o7000 != 0 || !private_group(stat.st_gid, uid)))
}

/// Account facts for the private-group rule; tests replace the system lookup.
#[derive(Clone)]
struct GroupFacts {
    owner_name: String,
    owner_gid: u32,
    members: Vec<String>,
    /// Another account uses the group as its primary group.
    shared_primary: bool,
}

#[cfg(test)]
thread_local! {
    static TEST_GROUP_FACTS: std::cell::RefCell<Option<GroupFacts>> =
        const { std::cell::RefCell::new(None) };
    static TEST_NSSWITCH: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

/// The owner's primary group, with no other member and no other account's primary group.
/// Only local account sources can prove that; a partial enumeration from LDAP or SSSD cannot.
fn private_group(gid: u32, uid: u32) -> bool {
    #[cfg(test)]
    let nsswitch = TEST_NSSWITCH
        .with_borrow(Clone::clone)
        .unwrap_or_else(|| "/etc/nsswitch.conf".into());
    #[cfg(not(test))]
    let nsswitch = Path::new("/etc/nsswitch.conf");
    fs::read_to_string(nsswitch).is_ok_and(|text| local_account_sources(&text))
        && group_facts(gid, uid).is_some_and(|facts| {
            facts.owner_gid == gid
                && !facts.shared_primary
                && facts
                    .members
                    .iter()
                    .all(|member| *member == facts.owner_name)
        })
}

/// Whether every `passwd` and `group` line lists only `files` and `systemd`, ignoring `[...]` actions.
fn local_account_sources(nsswitch: &str) -> bool {
    ["passwd", "group"].into_iter().all(|database| {
        let lines: Vec<_> = nsswitch
            .lines()
            .filter_map(|line| {
                let line = line.split('#').next().unwrap_or_default();
                let (name, sources) = line.split_once(':')?;
                (name.trim() == database).then_some(sources)
            })
            .collect();
        !lines.is_empty() && lines.into_iter().all(local_sources)
    })
}

fn local_sources(mut sources: &str) -> bool {
    let mut any = false;
    loop {
        let (names, action) = sources.split_once('[').unwrap_or((sources, ""));
        for name in names.split_whitespace() {
            if !matches!(name, "files" | "systemd") {
                return false;
            }
            any = true;
        }
        if !sources.contains('[') {
            return any;
        }
        // An unclosed action leaves the rest of the line unknown.
        let Some((_, rest)) = action.split_once(']') else {
            return false;
        };
        sources = rest;
    }
}

fn group_facts(gid: u32, uid: u32) -> Option<GroupFacts> {
    #[cfg(test)]
    if let Some(facts) = TEST_GROUP_FACTS.with_borrow(Clone::clone) {
        return Some(facts);
    }
    let owner = nix::unistd::User::from_uid(Uid::from_raw(uid)).ok()??;
    let group = nix::unistd::Group::from_gid(Gid::from_raw(gid)).ok()??;
    Some(GroupFacts {
        shared_primary: shared_primary_group(gid, uid)?,
        owner_name: owner.name,
        owner_gid: owner.gid.as_raw(),
        members: group.mem,
    })
}

/// Enumerate the account database; an enumeration error fails closed.
fn shared_primary_group(gid: u32, uid: u32) -> Option<bool> {
    static ENUMERATION: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = ENUMERATION.lock().ok()?;
    let mut shared = Some(false);
    // SAFETY: the mutex serialises getpwent's shared cursor; each entry is read before the next call.
    unsafe {
        libc::setpwent();
        loop {
            Errno::clear();
            let entry = libc::getpwent();
            if entry.is_null() {
                // getpwent(3) lists these errors; any other errno ends the stream.
                if matches!(
                    Errno::last(),
                    Errno::EINTR
                        | Errno::EIO
                        | Errno::EMFILE
                        | Errno::ENFILE
                        | Errno::ENOMEM
                        | Errno::ERANGE
                ) {
                    shared = None;
                }
                break;
            }
            if (*entry).pw_gid == gid && (*entry).pw_uid != uid {
                shared = Some(true);
                break;
            }
        }
        libc::endpwent();
    }
    shared
}

fn unchanged(info: &FileStat, expected: &FileStat) -> bool {
    identity(info) == identity(expected)
        && info.st_nlink == 1
        && info.st_size == expected.st_size
        && (info.st_mtime, info.st_mtime_nsec) == (expected.st_mtime, expected.st_mtime_nsec)
        && (info.st_ctime, info.st_ctime_nsec) == (expected.st_ctime, expected.st_ctime_nsec)
}

fn check_unchanged(dir: &File, name: &str, expected: &FileStat) -> Result<()> {
    if !entry(dir, name)
        .at("recheck transcript or recovery file")?
        .is_some_and(|info| unchanged(&info, expected))
    {
        return Err(RestoreError::Refused(
            "transcript or recovery file changed during restore",
        ));
    }
    Ok(())
}

fn check_entry(dir: &File, name: &str, file: &File) -> Result<()> {
    check_unchanged(
        dir,
        name,
        &fstat(file.as_raw_fd()).at("inspect transcript or recovery file")?,
    )
}

fn holder_pids(info: &FileStat) -> Vec<u32> {
    let Ok(locks) = fs::read_to_string("/proc/locks") else {
        return Vec::new();
    };
    let mut pids: Vec<_> = locks
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_ascii_whitespace();
            fields.next()?;
            if fields.next()? != "FLOCK" {
                return None;
            }
            let pid = fields.nth(2)?.parse::<u32>().ok()?;
            let mut device_inode = fields.next()?.split(':');
            let device_major = u64::from_str_radix(device_inode.next()?, 16).ok()?;
            let device_minor = u64::from_str_radix(device_inode.next()?, 16).ok()?;
            let inode = device_inode.next()?.parse::<libc::ino_t>().ok()?;
            (pid != 0
                && device_major == major(info.st_dev)
                && device_minor == minor(info.st_dev)
                && inode == info.st_ino)
                .then_some(pid)
        })
        .collect();
    pids.sort_unstable();
    pids.dedup();
    pids
}

struct Record {
    digest: String,
    bytes: u64,
    uid: u32,
    gid: u32,
    mode: u32,
    mtime_ns: i64,
}

impl Record {
    fn read(file: &File, expected_uid: u32, source_name: &str) -> Result<Self> {
        let invalid = || RestoreError::Refused("invalid transcript recovery record");
        let mut buffer = Vec::new();
        file.take(RECORD_LIMIT + 1)
            .read_to_end(&mut buffer)
            .at("read transcript recovery record")?;
        if buffer.len() as u64 > RECORD_LIMIT {
            return Err(invalid());
        }
        let text = std::str::from_utf8(&buffer).map_err(|_| invalid())?;
        let mut fields = std::collections::HashMap::new();
        for line in text.strip_suffix('\n').ok_or_else(invalid)?.split('\n') {
            let (key, value) = line.split_once('=').ok_or_else(invalid)?;
            if fields.insert(key, value).is_some() {
                return Err(invalid());
            }
        }
        let get = |key| fields.get(key).copied().ok_or_else(invalid);
        if fields.len() != 8
            || get("version")? != "1"
            || source_name.strip_suffix(".jsonl") != Some(get("native_id")?)
        {
            return Err(invalid());
        }
        let digest = get("sha256")?;
        if digest.len() != 64
            || !digest
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err(invalid());
        }
        let mode = get("mode")?;
        if mode.len() != 4 || !mode.bytes().all(|b| (b'0'..=b'7').contains(&b)) {
            return Err(invalid());
        }
        let mode = u32::from_str_radix(mode, 8).map_err(|_| invalid())?;
        let uid = decimal::<u32>(get("uid")?).ok_or_else(invalid)?;
        let gid = decimal::<u32>(get("gid")?)
            .filter(|gid| *gid != u32::MAX)
            .ok_or_else(invalid)?;
        let bytes = decimal::<u64>(get("bytes")?).ok_or_else(invalid)?;
        let mtime = get("mtime_ns")?;
        if uid != expected_uid
            || mode & 0o7022 != 0
            || !digits(mtime.strip_prefix('-').unwrap_or(mtime))
        {
            return Err(invalid());
        }
        let mtime_ns = mtime.parse().map_err(|_| invalid())?;
        Ok(Self {
            digest: digest.into(),
            bytes,
            uid,
            gid,
            mode,
            mtime_ns,
        })
    }

    fn verify_prefix(&self, file: &File) -> Result<()> {
        let mut hash = Sha256::new();
        if io::copy(&mut file.take(self.bytes), &mut hash).at("hash transcript prefix")?
            != self.bytes
        {
            return Err(RestoreError::Refused(
                "transcript is shorter than the recovery record",
            ));
        }
        if format!("{:x}", hash.finalize()) != self.digest {
            return Err(RestoreError::Refused(
                "transcript prefix SHA-256 differs from the recovery record",
            ));
        }
        Ok(())
    }

    fn apply(&self, file: &File) -> Result<()> {
        let fd = file.as_raw_fd();
        let info = fstat(fd).at("inspect anonymous transcript")?;
        if (info.st_uid, info.st_gid) != (self.uid, self.gid) {
            fchown(
                fd,
                Some(Uid::from_raw(self.uid)),
                Some(Gid::from_raw(self.gid)),
            )
            .at("set transcript owner and group")?;
        }
        fchmod(fd, Mode::from_bits_truncate(self.mode)).at("set transcript mode")?;
        let seconds = self.mtime_ns.div_euclid(1_000_000_000);
        let nanos = self.mtime_ns.rem_euclid(1_000_000_000);
        futimens(
            fd,
            &TimeSpec::new(0, libc::UTIME_OMIT as _),
            &TimeSpec::new(seconds as _, nanos as _),
        )
        .at("set transcript modification time")?;
        let info = fstat(fd).at("verify restored transcript metadata")?;
        if (info.st_uid, info.st_gid, info.st_mode & 0o7777) != (self.uid, self.gid, self.mode)
            || i128::from(info.st_mtime) != i128::from(seconds)
            || i128::from(info.st_mtime_nsec) != i128::from(nanos)
        {
            return Err(RestoreError::Refused(
                "restored transcript metadata differs from the recovery record",
            ));
        }
        Ok(())
    }
}

fn digits(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit())
}

fn decimal<T: std::str::FromStr>(value: &str) -> Option<T> {
    digits(value).then(|| value.parse().ok()).flatten()
}

fn check_restore_stop(
    cancel: &tokio_util::sync::CancellationToken,
    deadline: Option<Instant>,
) -> Result<()> {
    if cancel.is_cancelled() {
        Err(RestoreError::Cancelled)
    } else if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
        Err(RestoreError::TimedOut)
    } else {
        Ok(())
    }
}

fn decoder_exited(leader: nix::unistd::Pid) -> nix::Result<bool> {
    use nix::sys::wait::{Id, WaitPidFlag, WaitStatus, waitid};

    // Keep the direct child waitable so its PID pins this group across escalation.
    waitid(
        Id::Pid(leader),
        WaitPidFlag::WEXITED | WaitPidFlag::WNOHANG | WaitPidFlag::WNOWAIT,
    )
    .map(|status| status != WaitStatus::StillAlive)
}

fn stop_decoder_group(child: &mut std::process::Child) -> Result<std::process::ExitStatus> {
    use nix::{
        sys::signal::{Signal, killpg},
        unistd::{Pid, getpgid},
    };

    let leader = Pid::from_raw(child.id() as i32);
    let signal_group = |signal| -> nix::Result<()> {
        decoder_exited(leader)?;
        if getpgid(Some(leader))? != leader {
            return Err(Errno::EPERM);
        }
        match killpg(leader, signal) {
            Err(Errno::ESRCH) => Ok(()),
            result => result,
        }
    };
    signal_group(Signal::SIGTERM).at("terminate transcript decoder group")?;
    if !crate::process::wait_for_group_exit(leader).at("check transcript decoder group exit")? {
        signal_group(Signal::SIGKILL).at("kill transcript decoder group")?;
    }
    let status = child.wait().at("reap transcript decoder")?;
    if !crate::process::wait_for_group_exit(leader).at("verify transcript decoder group exit")? {
        return Err(RestoreError::Refused(
            "transcript decoder group did not exit",
        ));
    }
    Ok(status)
}

fn stop_decoder(child: &mut std::process::Child, own_group: bool) -> Result<()> {
    if own_group {
        stop_decoder_group(child)?;
    } else if child.try_wait().at("check transcript decoder")?.is_none() {
        // The unreaped direct child pins the PID through both signals.
        nix::sys::signal::kill(
            nix::unistd::Pid::from_raw(child.id() as i32),
            nix::sys::signal::Signal::SIGTERM,
        )
        .or_else(|error| {
            if error == Errno::ESRCH {
                Ok(())
            } else {
                Err(error)
            }
        })
        .at("terminate transcript decoder")?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        loop {
            if child.try_wait().at("reap transcript decoder")?.is_some() {
                return Ok(());
            }
            if std::time::Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        child.kill().at("kill transcript decoder")?;
        child.wait().at("reap transcript decoder")?;
    }
    Ok(())
}

fn wait_decoder(
    child: &mut std::process::Child,
    cancel: &tokio_util::sync::CancellationToken,
    deadline: Option<Instant>,
) -> Result<std::process::ExitStatus> {
    loop {
        if let Err(error) = check_restore_stop(cancel, deadline) {
            stop_decoder(child, deadline.is_some())?;
            return Err(error);
        }
        if deadline.is_some() {
            let leader = nix::unistd::Pid::from_raw(child.id() as i32);
            if decoder_exited(leader).at("observe transcript decoder exit")? {
                let status = stop_decoder_group(child)?;
                check_restore_stop(cancel, deadline)?;
                return Ok(status);
            }
        } else if let Some(status) = child.try_wait().at("wait for transcript decoder")? {
            return Ok(status);
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

fn decode(
    decoder: &Path,
    mut archive: &File,
    project: &File,
    bytes: u64,
    cancel: &tokio_util::sync::CancellationToken,
    deadline: Option<Instant>,
) -> Result<File> {
    if !decoder.is_absolute() {
        return Err(RestoreError::Refused(
            "decoder must be an absolute executable path",
        ));
    }
    let command = |archive: &File, args: &[&str]| -> Result<Command> {
        let mut cmd = Command::new(decoder);
        // The pane helper owns its group; only a deadline-bound retry needs a separate group.
        if deadline.is_some() {
            cmd.process_group(0);
        }
        cmd.args(args)
            .stdin(archive.try_clone().at("duplicate archive descriptor")?)
            .stderr(Stdio::null());
        Ok(cmd)
    };
    check_restore_stop(cancel, deadline)?;
    let mut test = command(archive, &["-q", "-t"])?
        .stdout(Stdio::null())
        .spawn()
        .at("run decoder archive test")?;
    if !wait_decoder(&mut test, cancel, deadline)?.success() {
        return Err(RestoreError::Refused("decoder archive test failed"));
    }
    archive.rewind().at("rewind tested archive")?;
    let mut temporary = open_file(Some(project), ".", OFlag::O_TMPFILE | OFlag::O_RDWR, 0o600)
        .at("open anonymous transcript")?;
    check_restore_stop(cancel, deadline)?;
    let mut child = command(archive, &["-q", "-d", "-c"])?
        .stdout(Stdio::piped())
        .spawn()
        .at("start transcript decoder")?;
    let mut output = child.stdout.take().expect("piped decoder stdout");
    let mut exit_status = None;
    let mut group_cleanup_started = false;
    let result = (|| -> Result<(u64, bool)> {
        let mut copied = 0;
        let mut buffer = [0; 8192];
        loop {
            check_restore_stop(cancel, deadline)?;
            if deadline.is_some()
                && !group_cleanup_started
                && decoder_exited(nix::unistd::Pid::from_raw(child.id() as i32))
                    .at("observe transcript decoder exit")?
            {
                // A worker may still hold stdout after the leader exits.
                group_cleanup_started = true;
                exit_status = Some(stop_decoder_group(&mut child)?);
            }
            let mut fd = libc::pollfd {
                fd: output.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: The decoder stdout owns this descriptor until the poll returns.
            match unsafe { libc::poll(&mut fd, 1, 10) } {
                0 if exit_status.is_some() => {
                    return Err(RestoreError::Refused(
                        "transcript decoder stdout stayed open",
                    ));
                }
                0 => continue,
                -1 if Errno::last() == Errno::EINTR => continue,
                -1 => return Err(io::Error::last_os_error()).at("poll transcript decoder"),
                _ => {}
            }
            let limit = (bytes - copied).min(buffer.len() as u64).max(1) as usize;
            let count = output
                .read(&mut buffer[..limit])
                .at("read transcript decoder")?;
            if count == 0 || copied == bytes {
                return Ok((copied, count != 0));
            }
            std::io::Write::write_all(&mut temporary, &buffer[..count])
                .at("write anonymous transcript")?;
            copied += count as u64;
        }
    })();
    // Close the pipe before waiting so a decoder with excess output can exit.
    drop(output);
    let (copied, extra) = match result {
        Ok(result) => result,
        Err(error) => {
            if !group_cleanup_started {
                stop_decoder(&mut child, deadline.is_some())?;
            }
            return Err(error);
        }
    };
    let status = match exit_status {
        Some(status) => status,
        None => wait_decoder(&mut child, cancel, deadline)?,
    };
    if extra || (status.success() && copied != bytes) {
        return Err(RestoreError::Refused(
            "decoded transcript size differs from the recovery record",
        ));
    }
    if !status.success() {
        return Err(RestoreError::Refused("transcript decoder failed"));
    }
    Ok(temporary)
}

fn cleanup(
    project: &File,
    files: &[(&str, &FileStat)],
    check_source: impl Fn() -> Result<()>,
    sync_dir: impl FnOnce(&File) -> io::Result<()>,
) -> Result<()> {
    for (name, expected) in files {
        check_source()?;
        let result = (|| {
            check_unchanged(project, name, expected)?;
            unlinkat(Some(project.as_raw_fd()), *name, UnlinkatFlags::NoRemoveDir)
                .at("remove recovery file")
        })();
        if let Err(error) = result {
            tracing::warn!(recovery_file = name, %error, "transcript recovery cleanup failed");
            break;
        }
    }
    if let Err(error) = sync_dir(project) {
        tracing::warn!(%error, "sync after transcript recovery cleanup failed");
    }
    check_source()
}

#[cfg(test)]
mod tests {
    use std::{
        cell::Cell,
        fs::{self, File, OpenOptions},
        io::{self, BufRead, BufReader, Read, Write},
        os::{
            fd::{AsFd, AsRawFd, FromRawFd, OwnedFd},
            unix::{
                fs::{MetadataExt, OpenOptionsExt, PermissionsExt, symlink},
                process::{CommandExt, ExitStatusExt},
            },
        },
        path::{Path, PathBuf},
        process::{Child, Command, Stdio},
        time::{Duration, Instant},
    };

    use nix::{
        libc,
        poll::{PollFd, PollFlags, poll},
        sys::{
            signal::{Signal, killpg},
            stat::Mode,
            wait::{Id, WaitPidFlag, WaitStatus, waitid},
        },
        unistd::{Pid, getegid, geteuid, getpgid, mkfifo},
    };
    use tempfile::{TempDir, tempdir_in};

    use super::{ConversationLock, RestoreError};

    const SID: &str = "b27a016d-ecaa-4af5-b6af-995bd6ef2dcc";
    const SOURCE: &[u8] = b"{\"type\":\"user\"}\n";
    const DIGEST: &str = "9848ab0b020271bde26d2924202ad1f04d81b0866c0bc20653a11d2c90d2db91";
    const MTIME_SECONDS: i64 = 1_729_100_000;
    const MTIME_NANOS: i64 = 123_456_789;
    const LIMIT: Duration = Duration::from_secs(8);
    const CWD: &str = "/fixture/writer_test";
    const SLUG: &str = "-fixture-writer-test";
    const CHILD_TEST: &str = "claude_transcript_restore::tests::fixture_child";

    struct Fixture {
        root: TempDir,
        projects: PathBuf,
        project: PathBuf,
        source: PathBuf,
        archive: PathBuf,
        meta: PathBuf,
        calls: PathBuf,
        decoder: PathBuf,
    }

    impl Fixture {
        fn new() -> Self {
            let root = Path::new(env!("CARGO_MANIFEST_DIR"))
                .ancestors()
                .find(|path| path.file_name() == Some(".scratch".as_ref()))
                .map_or_else(tempfile::tempdir, tempdir_in)
                .unwrap();
            let projects = root.path().join(".claude/projects");
            let project = projects.join(SLUG);
            fs::create_dir_all(&project).unwrap();
            for dir in [&projects, &project] {
                fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
            }
            let fixture = Self {
                source: project.join(format!("{SID}.jsonl")),
                archive: project.join(format!("{SID}.jsonl.zst")),
                meta: project.join(format!("{SID}.jsonl.zst.meta")),
                calls: root.path().join("decoder-calls"),
                decoder: root.path().join("decoder"),
                root,
                projects,
                project,
            };
            fixture.script("-t) [ \"$#\" -eq 2 ] && exec /bin/cat >/dev/null ;;\n-d) [ \"$#\" -eq 3 ] && [ \"$3\" = -c ] && exec /bin/cat ;;\n");
            fixture
        }

        fn script(&self, cases: &str) {
            fs::write(&self.decoder, format!("#!/bin/bash\ncd -- \"${{0%/*}}\" || exit 1\n[ \"$1\" = -q ] || exit 2\nprintf '%s\\n' \"$*\" >> decoder-calls\ncase \"$2\" in\n{cases}*) exit 2 ;;\nesac\n")).unwrap();
            fs::set_permissions(&self.decoder, fs::Permissions::from_mode(0o700)).unwrap();
        }

        fn record(&self, bytes: usize, digest: &str) -> String {
            format!(
                "version=1\nnative_id={SID}\nsha256={digest}\nbytes={bytes}\nuid={}\ngid={}\nmode=0640\nmtime_ns={MTIME_SECONDS}{MTIME_NANOS:09}\n",
                geteuid(),
                getegid()
            )
        }

        fn pair(&self) {
            write_private(&self.archive, SOURCE);
            write_private(&self.meta, self.record(SOURCE.len(), DIGEST));
        }

        fn lock(&self) -> ConversationLock {
            ConversationLock::acquire(
                self.root.path(),
                None,
                Path::new(CWD),
                SID,
                geteuid().as_raw(),
            )
            .unwrap()
        }

        fn prepare(&self) -> Result<(), RestoreError> {
            self.lock().prepare(None, &self.decoder)
        }

        fn snapshot(&self) -> Vec<(PathBuf, Vec<u8>)> {
            let mut files: Vec<_> = fs::read_dir(&self.project)
                .unwrap()
                .map(|entry| {
                    let entry = entry.unwrap();
                    (entry.file_name().into(), fs::read(entry.path()).unwrap())
                })
                .collect();
            files.sort();
            files
        }

        fn unchanged_on_error(&self, message: &str) {
            let before = self.snapshot();
            let err = self.prepare().unwrap_err();
            assert!(err.to_string().contains(message), "{err}");
            assert_eq!(self.snapshot(), before);
        }

        fn child(&self, action: &str) -> TestChild {
            TestChild(
                Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", CHILD_TEST, "--nocapture"])
                    .process_group(0)
                    .env("BC_RESTORE_TEST_CHILD", action)
                    .env("CLAUDE_CONFIG_DIR", self.projects.parent().unwrap())
                    .env("HOME", self.root.path())
                    .env("DISABLE_CLI_TRANSCRIPT_INGEST", "1")
                    .stdin(Stdio::piped())
                    .stdout(Stdio::null())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap(),
                true,
            )
        }
    }

    fn write_private(path: &Path, data: impl AsRef<[u8]>) {
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .unwrap()
            .write_all(data.as_ref())
            .unwrap();
    }

    #[test]
    fn incomplete_pairs_preserve_files() {
        let f = Fixture::new();
        write_private(&f.archive, SOURCE);
        f.unchanged_on_error("incomplete");
        assert!(!f.calls.exists());
        let f = Fixture::new();
        write_private(&f.meta, f.record(SOURCE.len(), DIGEST));
        f.unchanged_on_error("incomplete");
        assert!(!f.calls.exists());
    }

    #[test]
    fn missing_store_writes_nothing_and_non_directory_refuses() {
        let f = Fixture::new();
        let config = f.root.path().join("missing-config");
        let acquire = || {
            ConversationLock::acquire(
                f.root.path(),
                Some(&config),
                Path::new(CWD),
                SID,
                geteuid().as_raw(),
            )
        };
        assert!(matches!(acquire(), Err(RestoreError::NoStore)));
        assert!(!config.exists());
        assert!(!f.calls.exists());
        fs::create_dir(&config).unwrap();
        write_private(&config.join("projects"), b"regular file");
        let err = acquire().unwrap_err();
        assert!(!matches!(err, RestoreError::NoStore));
        assert!(err.to_string().contains("projects directory"), "{err}");
        assert_eq!(fs::read(config.join("projects")).unwrap(), b"regular file");
        assert!(!f.calls.exists());
    }

    #[test]
    fn absent_files_take_lock_without_decoder() {
        let f = Fixture::new();
        let lock = f.lock();
        lock.prepare(None, &f.decoder).unwrap();
        assert!(matches!(
            ConversationLock::acquire(f.root.path(), None, Path::new(CWD), SID, geteuid().as_raw()),
            Err(RestoreError::Busy { .. })
        ));
        assert!(f.snapshot().is_empty());
        assert!(!f.calls.exists());
    }

    #[test]
    fn short_and_divergent_transcripts_preserve_all_files() {
        let f = Fixture::new();
        f.pair();
        write_private(&f.source, &SOURCE[..SOURCE.len() - 1]);
        f.unchanged_on_error("shorter");
        fs::write(&f.source, vec![b'x'; SOURCE.len() + 10]).unwrap();
        f.unchanged_on_error("prefix");
        assert!(!f.calls.exists());
    }

    #[test]
    fn matching_longer_transcript_preserves_pair() {
        let f = Fixture::new();
        f.pair();
        write_private(&f.source, [SOURCE, b"new turn\n"].concat());
        let before = f.snapshot();
        f.prepare().unwrap();
        assert_eq!(f.snapshot(), before);
        assert!(!f.calls.exists());
    }

    #[test]
    fn plain_transcript_skips_decoder_resolution() {
        let f = Fixture::new();
        write_private(&f.source, SOURCE);
        f.lock()
            .prepare_with_decoder(
                None,
                || panic!("plain transcript must not resolve a decoder"),
                &tokio_util::sync::CancellationToken::new(),
                None,
            )
            .unwrap();
        assert_eq!(fs::read(&f.source).unwrap(), SOURCE);
    }

    #[test]
    fn lone_recovery_file_and_transcript_remain_unchanged() {
        for archive in [true, false] {
            let f = Fixture::new();
            let orphan = if archive { &f.archive } else { &f.meta };
            write_private(&f.source, SOURCE);
            write_private(orphan, b"orphan");
            let before = f.snapshot();
            f.prepare().unwrap();
            assert_eq!(f.snapshot(), before);
            assert!(!f.calls.exists());
        }
    }

    const LOCAL_NSS: &str = "passwd: files systemd\ngroup: files [SUCCESS=merge] systemd\n";

    /// The injected account facts stand in for a second group member, which a test cannot create.
    fn inject_group_facts(owner_gid: u32, members: &[&str], shared_primary: bool) {
        super::TEST_GROUP_FACTS.set(Some(super::GroupFacts {
            owner_name: "owner".into(),
            owner_gid,
            members: members.iter().map(|name| name.to_string()).collect(),
            shared_primary,
        }));
    }

    /// Point the account-source check at a fixture file; `None` leaves the file missing.
    fn inject_nsswitch(f: &Fixture, text: Option<&str>) {
        let path = f.root.path().join("nsswitch.conf");
        if let Some(text) = text {
            fs::write(&path, text).unwrap();
        }
        super::TEST_NSSWITCH.set(Some(path));
    }

    #[test]
    fn nsswitch_accepts_only_local_account_sources() {
        for (text, local) in [
            (LOCAL_NSS, true),
            ("passwd: files\n# group: ldap\ngroup: systemd files\n", true),
            ("passwd: files sss\ngroup: files\n", false),
            ("passwd: compat\ngroup: compat\n", false),
            ("passwd: files ldap\ngroup: files\n", false),
            ("passwd: files\n", false),
            ("passwd: files\ngroup:\n", false),
            ("passwd: files [NOTFOUND=return ldap\ngroup: files\n", false),
            ("passwd: files\ngroup: files\ngroup: files winbind\n", false),
        ] {
            assert_eq!(super::local_account_sources(text), local, "{text}");
        }
    }

    #[test]
    fn private_group_store_restores_and_resumes() {
        let gid = getegid().as_raw();
        inject_group_facts(gid, &["owner"], false);
        let f = Fixture::new();
        inject_nsswitch(&f, Some(LOCAL_NSS));
        f.pair();
        for dir in [&f.projects, &f.project] {
            std::os::unix::fs::chown(dir, None, Some(gid)).unwrap();
            fs::set_permissions(dir, fs::Permissions::from_mode(0o775)).unwrap();
        }
        f.prepare().unwrap();
        assert_eq!(fs::read(&f.source).unwrap(), SOURCE);
        assert!(!f.archive.exists() && !f.meta.exists());
        fs::set_permissions(&f.source, fs::Permissions::from_mode(0o664)).unwrap();
        f.prepare().unwrap();
        assert!(f.lock().open_for_append(None).unwrap().is_some());
        assert_eq!(fs::read(&f.source).unwrap(), SOURCE);
    }

    #[test]
    fn group_write_outside_a_private_group_refuses() {
        let gid = getegid().as_raw();
        let other: &[&str] = &["owner", "other"];
        let none: &[&str] = &[];
        let sss = Some("passwd: files sss\ngroup: files sss\n");
        let local = Some(LOCAL_NSS);
        for (case, nsswitch, owner_gid, members, shared, dir_mode, file_mode) in [
            ("another member", local, gid, other, false, 0o775, 0o664),
            ("another primary user", local, gid, none, true, 0o775, 0o664),
            (
                "not the primary group",
                local,
                gid ^ 1,
                none,
                false,
                0o775,
                0o664,
            ),
            ("world writable", local, gid, none, false, 0o777, 0o666),
            ("special bit", local, gid, none, false, 0o2775, 0o2664),
            ("remote accounts", sss, gid, none, false, 0o775, 0o664),
            ("no nsswitch", None, gid, none, false, 0o775, 0o664),
        ] {
            inject_group_facts(owner_gid, members, shared);
            for target in 0..3 {
                let f = Fixture::new();
                inject_nsswitch(&f, nsswitch);
                write_private(&f.source, SOURCE);
                let (path, mode, reason) = [
                    (
                        &f.projects,
                        dir_mode,
                        "Claude projects directory allows writes by other users",
                    ),
                    (
                        &f.project,
                        dir_mode,
                        "unsafe Claude project directory owner or mode",
                    ),
                    (
                        &f.source,
                        file_mode,
                        "unsafe transcript or recovery file type, owner, mode, or link count",
                    ),
                ][target];
                std::os::unix::fs::chown(path, None, Some(gid)).unwrap();
                fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
                let result = ConversationLock::acquire(
                    f.root.path(),
                    None,
                    Path::new(CWD),
                    SID,
                    geteuid().as_raw(),
                )
                .and_then(|lock| lock.prepare(None, &f.decoder));
                assert!(
                    matches!(result, Err(RestoreError::Refused(refused)) if refused == reason),
                    "{case}, target {target}: {result:?}"
                );
                assert_eq!(fs::read(&f.source).unwrap(), SOURCE);
            }
        }
    }

    #[test]
    fn system_account_lookup_does_not_fail_closed() {
        let owner = nix::unistd::User::from_uid(geteuid()).unwrap().unwrap();
        let facts = super::group_facts(owner.gid.as_raw(), geteuid().as_raw())
            .expect("the account lookup failed closed for the test user");
        assert_eq!(facts.owner_gid, owner.gid.as_raw());
        assert_eq!(facts.owner_name, owner.name);
    }

    #[test]
    fn restores_metadata_and_syncs_before_cleanup() {
        let f = Fixture::new();
        f.pair();
        let syncs = Cell::new(0);
        f.lock()
            .prepare_with(
                None,
                &f.decoder,
                || assert!(!f.source.exists()),
                |dir| {
                    assert_eq!(fs::read(&f.source).unwrap(), SOURCE);
                    let info = fs::metadata(&f.source).unwrap();
                    assert_eq!(info.uid(), geteuid().as_raw());
                    assert_eq!(info.gid(), getegid().as_raw());
                    assert_eq!(info.mode() & 0o7777, 0o640);
                    assert_eq!(info.mtime(), MTIME_SECONDS);
                    assert_eq!(info.mtime_nsec(), MTIME_NANOS);
                    assert_eq!(f.archive.exists(), syncs.get() == 0);
                    assert_eq!(f.meta.exists(), syncs.get() == 0);
                    dir.sync_all()?;
                    syncs.set(syncs.get() + 1);
                    Ok(())
                },
            )
            .unwrap();
        assert_eq!(syncs.get(), 2);
        assert_eq!(fs::read_to_string(&f.calls).unwrap(), "-q -t\n-q -d -c\n");
    }

    #[test]
    fn missing_published_transcript_preserves_recovery_pair() {
        let f = Fixture::new();
        f.pair();
        let before = f.snapshot();
        let removed = Cell::new(false);
        f.lock()
            .prepare_with(
                None,
                &f.decoder,
                || {},
                |dir| {
                    dir.sync_all()?;
                    if !removed.replace(true) {
                        fs::remove_file(&f.source)?;
                    }
                    Ok(())
                },
            )
            .unwrap_err();
        assert!(removed.get());
        assert_eq!(f.snapshot(), before);
    }

    #[test]
    fn missing_transcript_preserves_orphan() {
        let f = Fixture::new();
        write_private(&f.source, SOURCE);
        write_private(&f.archive, SOURCE);
        f.lock()
            .prepare_with(
                None,
                &f.decoder,
                || fs::remove_file(&f.source).unwrap(),
                File::sync_all,
            )
            .unwrap_err();
        assert!(!f.source.exists());
        assert_eq!(fs::read(&f.archive).unwrap(), SOURCE);
        assert!(!f.calls.exists());
    }

    #[test]
    fn transcript_truncated_after_prefix_hash_refuses_resume() {
        let f = Fixture::new();
        f.pair();
        write_private(&f.source, SOURCE);
        let error = f
            .lock()
            .prepare_with(
                None,
                &f.decoder,
                || fs::write(&f.source, b"").unwrap(),
                File::sync_all,
            )
            .unwrap_err();
        assert!(error.to_string().contains("changed"), "{error}");
        assert!(fs::read(&f.source).unwrap().is_empty());
        assert_eq!(fs::read(&f.archive).unwrap(), SOURCE);
        assert_eq!(
            fs::read_to_string(&f.meta).unwrap(),
            f.record(SOURCE.len(), DIGEST)
        );
        assert!(!f.calls.exists());
    }

    #[test]
    fn failed_publication_sync_preserves_recovery_pair() {
        let f = Fixture::new();
        f.pair();
        let err = f
            .lock()
            .prepare_with(
                None,
                &f.decoder,
                || {},
                |_| Err(io::Error::other("fixture sync error")),
            )
            .unwrap_err();
        assert!(err.to_string().contains("fixture sync error"), "{err}");
        assert_eq!(fs::read(&f.source).unwrap(), SOURCE);
        assert_eq!(fs::read(&f.archive).unwrap(), SOURCE);
        assert!(f.meta.exists());
    }

    #[test]
    fn invalid_digest_size_and_decoder_preserve_pair() {
        let f = Fixture::new();
        f.pair();
        fs::write(&f.meta, f.record(SOURCE.len(), &"0".repeat(64))).unwrap();
        f.unchanged_on_error("SHA-256");
        fs::write(&f.meta, f.record(SOURCE.len() + 1, DIGEST)).unwrap();
        f.unchanged_on_error("size");
        fs::write(&f.meta, f.record(SOURCE.len() - 1, DIGEST)).unwrap();
        f.unchanged_on_error("size");
        f.pair();
        f.script("-t) exit 1 ;;\n");
        f.unchanged_on_error("decoder");
        f.script("-t) exec /bin/cat >/dev/null ;;\n-d) exit 1 ;;\n");
        f.unchanged_on_error("decoder");
    }

    #[test]
    fn malformed_records_preserve_pair() {
        let f = Fixture::new();
        f.pair();
        let valid = f.record(SOURCE.len(), DIGEST);
        for malformed in [
            valid.trim_end().into(),
            format!("{valid}version=1\n"),
            format!("{valid}wrong=1\n"),
            valid.replace("version=1\n", ""),
            valid.replace("version=1", "version=2"),
            valid.replace("mode=0640", "mode=0666"),
            valid.replace("mode=0640", "mode=640"),
            valid.replace("uid=", "uid=+"),
            valid.replace(SID, &SID.to_uppercase()),
            valid.replace(DIGEST, &DIGEST.to_uppercase()),
            "x".repeat(4097),
        ] {
            fs::write(&f.meta, malformed).unwrap();
            f.unchanged_on_error("record");
        }
        assert!(!f.calls.exists());
    }

    #[test]
    fn competing_destination_keeps_its_bytes() {
        let f = Fixture::new();
        f.pair();
        let before = f.snapshot();
        let err = f
            .lock()
            .prepare_with(
                None,
                &f.decoder,
                || fs::write(&f.source, b"competing transcript").unwrap(),
                File::sync_all,
            )
            .unwrap_err();
        assert!(err.to_string().contains("destination"), "{err}");
        assert_eq!(fs::read(&f.source).unwrap(), b"competing transcript");
        assert_eq!(
            f.snapshot()
                .into_iter()
                .filter(|(name, _)| name != Path::new(f.source.file_name().unwrap()))
                .collect::<Vec<_>>(),
            before
        );
    }

    #[test]
    fn config_aliases_share_the_same_lock_inode() {
        let f = Fixture::new();
        let alias = f.root.path().join("config-alias");
        fs::create_dir(&alias).unwrap();
        symlink(&f.projects, alias.join("projects")).unwrap();
        let lock = f.lock();
        let path = f
            .projects
            .join(".bettercoding-locks")
            .join(format!("{SID}.lock"));
        let info = fs::metadata(&path).unwrap();
        let via_alias = || {
            ConversationLock::acquire(
                f.root.path(),
                Some(&alias),
                Path::new(CWD),
                SID,
                geteuid().as_raw(),
            )
        };
        assert!(matches!(via_alias(), Err(RestoreError::Busy { .. })));
        drop(lock);
        let _lock = via_alias().unwrap();
        assert_eq!(fs::metadata(path).unwrap().ino(), info.ino());
    }

    #[test]
    fn contention_names_holder_pid() {
        let f = Fixture::new();
        let mut child = f.child("lock");
        let mut ready = child.0.stderr.take().unwrap();
        wait_readable(&ready);
        let mut byte = [0];
        ready.read_exact(&mut byte).unwrap();
        assert_eq!(&byte, b"R");
        let pid = child.0.id();
        let err =
            ConversationLock::acquire(f.root.path(), None, Path::new(CWD), SID, geteuid().as_raw())
                .unwrap_err();
        assert!(
            matches!(&err, RestoreError::Busy { holder_pids, .. } if holder_pids == &[pid]),
            "{err}"
        );
        assert!(err.to_string().contains(&pid.to_string()));
        drop(child.0.stdin.take());
        assert!(child.wait().success());
    }

    #[test]
    fn title_sidecar_rejects_an_existing_temp_symlink() {
        let f = Fixture::new();
        write_private(&f.source, SOURCE);
        let sidecar_dir = f.project.join(SID);
        fs::create_dir(&sidecar_dir).unwrap();
        fs::set_permissions(&sidecar_dir, fs::Permissions::from_mode(0o700)).unwrap();
        let temp = "custom-title.json.fixture.tmp";
        symlink(&f.source, sidecar_dir.join(temp)).unwrap();
        let dir = super::open_absolute_dir(&sidecar_dir).unwrap();
        let result = super::publish_title_sidecar(&dir, temp, br#"{"customTitle":"new title"}"#);
        assert!(
            matches!(result, Err(RestoreError::Io { operation: "create exclusive title sidecar temp file", source }) if source.kind() == io::ErrorKind::AlreadyExists)
        );
        assert_eq!(fs::read(&f.source).unwrap(), SOURCE);
        assert_eq!(fs::read_link(sidecar_dir.join(temp)).unwrap(), f.source);
        assert!(!sidecar_dir.join("custom-title.json").exists());
    }

    #[test]
    fn try_acquire_for_current_user_reports_contention_and_reuses_the_lock() {
        let f = Fixture::new();
        let held = f.lock();
        let acquire = || {
            ConversationLock::try_acquire_for_current_user(f.root.path(), None, Path::new(CWD), SID)
        };
        assert!(matches!(acquire(), Err(RestoreError::Busy { .. })));
        drop(held);
        let _lock = acquire().unwrap();
    }

    #[test]
    fn foreign_lock_directory_refuses_with_owner_reason() {
        let f = Fixture::new();
        drop(f.lock());
        let foreign = geteuid().as_raw() ^ 1;
        let err = ConversationLock::acquire(f.root.path(), None, Path::new(CWD), SID, foreign)
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("lock directory belongs to another user"),
            "{err}"
        );
    }

    #[test]
    fn cleanup_preserves_archive_replaced_during_source_check() {
        let f = Fixture::new();
        f.pair();
        write_private(&f.source, SOURCE);
        let replacement = f.root.path().join("replacement");
        write_private(&replacement, b"replacement archive");
        let project = File::open(&f.project).unwrap();
        let archive = File::open(&f.archive).unwrap();
        let archive_info = super::fstat(archive.as_raw_fd()).unwrap();
        let record = File::open(&f.meta).unwrap();
        let record_info = super::fstat(record.as_raw_fd()).unwrap();
        let lock = f.lock();
        let source = File::open(&f.source).unwrap();
        let source_info = super::fstat(source.as_raw_fd()).unwrap();
        let [_, archive_name, record_name] = lock.names.each_ref().map(String::as_str);
        super::cleanup(
            &project,
            &[(archive_name, &archive_info), (record_name, &record_info)],
            || {
                lock.check_cleanup_source(Path::new(SLUG), &project, &source_info)?;
                if replacement.exists() {
                    fs::rename(&replacement, &f.archive).unwrap();
                }
                Ok(())
            },
            File::sync_all,
        )
        .unwrap();
        assert_eq!(fs::read(&f.archive).unwrap(), b"replacement archive");
        assert_eq!(fs::read(&f.source).unwrap(), SOURCE);
        assert_eq!(
            fs::read_to_string(&f.meta).unwrap(),
            f.record(SOURCE.len(), DIGEST)
        );
    }

    #[test]
    fn dropping_restore_before_ready_terminates_blocked_decoder() {
        let f = Fixture::new();
        f.pair();
        let make_fifo = |name| {
            let path = f.root.path().join(name);
            mkfifo(&path, Mode::S_IRUSR | Mode::S_IWUSR).unwrap();
            OpenOptions::new()
                .read(true)
                .write(true)
                .custom_flags(libc::O_NONBLOCK)
                .open(path)
                .unwrap()
        };
        let started = make_fifo("started");
        let ready = make_fifo("ready");
        let gate = make_fifo("gate");
        f.script("-t) exec /bin/cat >/dev/null ;;\n-d) exec 3<gate; printf '%s\\n' \"$$\" > started; read -r -t 120 -u 3 && printf 'ready\\n' > ready ;;\n");
        let child = f.child("restore");
        wait_readable(&started);
        let mut pid = String::new();
        BufReader::new(started).read_line(&mut pid).unwrap();
        let decoder = decoder_pidfd(pid.trim().parse().unwrap(), child.pid());
        let mut readiness = [PollFd::new(ready.as_fd(), PollFlags::POLLIN)];
        assert_eq!(poll(&mut readiness, 0u16).unwrap(), 0);
        drop(child);
        let mut exits = [PollFd::new(decoder.as_fd(), PollFlags::POLLIN)];
        let exited = poll(&mut exits, 8_000u16).unwrap() == 1;
        drop(gate);
        if !exited {
            wait_readable(&decoder);
        }
        assert!(exited, "decoder survived fixture drop");
    }

    #[test]
    fn cancelled_restore_reaps_decoder_and_preserves_archive_pair() {
        let f = Fixture::new();
        f.pair();
        let before = f.snapshot();
        for name in ["ready", "gate"] {
            mkfifo(&f.root.path().join(name), Mode::S_IRUSR | Mode::S_IWUSR).unwrap();
        }
        let ready = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(f.root.path().join("ready"))
            .unwrap();
        let ready_path = f.root.path().join("ready");
        let gate_path = f.root.path().join("gate");
        f.script(&format!("-t) exec /bin/cat >/dev/null ;;\n-d) exec 3<>{}; printf '%s\\n' \"$$\" > {}; read -r -t 8 -u 3 ;;\n", gate_path.display(), ready_path.display()));
        let cancel = tokio_util::sync::CancellationToken::new();
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| f.lock().prepare_cancellable(None, &f.decoder, &cancel));
            wait_readable(&ready);
            let mut pid = String::new();
            BufReader::new(ready).read_line(&mut pid).unwrap();
            let pid: u32 = pid.trim().parse().unwrap();
            assert!(Path::new(&format!("/proc/{pid}/stat")).exists());
            cancel.cancel();
            assert!(matches!(
                worker.join().unwrap(),
                Err(RestoreError::Cancelled)
            ));
            assert!(!Path::new(&format!("/proc/{pid}/stat")).exists());
        });
        assert_eq!(f.snapshot(), before);
        let _lock = f.lock();
    }

    #[test]
    fn retry_reaps_group_after_decoder_exits_with_error() {
        let f = Fixture::new();
        f.pair();
        let before = f.snapshot();
        // The worker inherits both ignored TERM and the decoder's stdout.
        f.script("-t) exec /bin/cat >/dev/null ;;\n-d) trap '' TERM; /bin/sleep 20 & printf '%s %s\\n' \"$$\" \"$!\" > decoder-group; exit 1 ;;\n");
        let err = f
            .lock()
            .prepare_before(
                None,
                &f.decoder,
                &tokio_util::sync::CancellationToken::new(),
                Some(Instant::now() + LIMIT),
            )
            .unwrap_err();
        assert!(matches!(
            err,
            RestoreError::Refused("transcript decoder failed")
        ));
        let pids = fs::read_to_string(f.root.path().join("decoder-group")).unwrap();
        let (leader, worker) = pids.trim().split_once(' ').unwrap();
        let leader = Pid::from_raw(leader.parse().unwrap());
        assert_ne!(leader.as_raw(), worker.parse::<i32>().unwrap());
        assert!(crate::process::wait_for_group_exit(leader).unwrap());
        assert_eq!(f.snapshot(), before);
        let _lock = f.lock();
    }

    #[test]
    fn killed_restore_leaves_no_directory_entry() {
        let f = Fixture::new();
        f.pair();
        let before = f.snapshot();
        for name in ["ready", "gate"] {
            mkfifo(&f.root.path().join(name), Mode::S_IRUSR | Mode::S_IWUSR).unwrap();
        }
        let ready = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(f.root.path().join("ready"))
            .unwrap();
        f.script("-t) exec /bin/cat >/dev/null ;;\n-d) exec 3<>gate; /bin/sleep 8 & printf '%s %s\\n' \"$$\" \"$!\" > ready; read -r -t 8 -u 3 ;;\n");
        let mut child = f.child("restore");
        wait_readable(&ready);
        let mut pids = String::new();
        BufReader::new(ready).read_line(&mut pids).unwrap();
        let (decoder_pid, worker_pid) = pids.trim().split_once(' ').unwrap();
        let decoder = decoder_pidfd(decoder_pid.parse().unwrap(), child.pid());
        let worker = decoder_pidfd(worker_pid.parse().unwrap(), child.pid());
        child.signal_group(Signal::SIGTERM).unwrap();
        assert_eq!(child.wait().signal(), Some(libc::SIGTERM));
        wait_readable(&decoder);
        wait_readable(&worker);
        assert_eq!(f.snapshot(), before);
    }

    #[test]
    fn path_scan_detects_duplicates_and_conflicting_hints() {
        let f = Fixture::new();
        f.pair();
        let alternate = f.projects.join("alternate");
        fs::create_dir(&alternate).unwrap();
        fs::set_permissions(&alternate, fs::Permissions::from_mode(0o700)).unwrap();
        let alternate_file = alternate.join(f.source.file_name().unwrap());
        fs::write(&alternate_file, SOURCE).unwrap();
        let lock = f.lock();
        let err = lock.prepare(Some(&alternate_file), &f.decoder).unwrap_err();
        assert!(err.to_string().contains("multiple"), "{err}");
        let outside = f.root.path().join("foreign/projects/slug");
        fs::create_dir_all(&outside).unwrap();
        let err = lock
            .prepare(
                Some(&outside.join(f.source.file_name().unwrap())),
                &f.decoder,
            )
            .unwrap_err();
        assert!(err.to_string().contains("store"), "{err}");
        assert!(!f.calls.exists());
    }

    #[test]
    fn scan_finds_alternate_slug_and_append_keeps_archive_untouched() {
        let f = Fixture::new();
        let alternate = f.projects.join("alternate");
        fs::create_dir(&alternate).unwrap();
        fs::set_permissions(&alternate, fs::Permissions::from_mode(0o700)).unwrap();
        let source = alternate.join(f.source.file_name().unwrap());
        write_private(&source, SOURCE);
        let lock = f.lock();
        lock.open_for_append(None)
            .unwrap()
            .unwrap()
            .write_all(b"appended")
            .unwrap();
        assert_eq!(fs::read(source).unwrap(), [SOURCE, b"appended"].concat());
        assert!(!f.calls.exists());
    }

    #[test]
    fn long_cwd_slug_falls_back_to_one_level_scan() {
        let f = Fixture::new();
        f.pair();
        let cwd = PathBuf::from(format!("/{}/{}", "a".repeat(150), "b".repeat(150)));
        let lock =
            ConversationLock::acquire(f.root.path(), None, &cwd, SID, geteuid().as_raw()).unwrap();
        lock.prepare(None, &f.decoder).unwrap();
        assert_eq!(fs::read(&f.source).unwrap(), SOURCE);
    }

    #[test]
    fn unsafe_entries_refuse_without_decoder() {
        let f = Fixture::new();
        f.pair();
        symlink(&f.archive, &f.source).unwrap();
        assert!(f.prepare().unwrap_err().to_string().contains("unsafe"));
        fs::remove_file(&f.source).unwrap();
        fs::hard_link(&f.archive, &f.source).unwrap();
        assert!(f.prepare().unwrap_err().to_string().contains("unsafe"));
        assert!(!f.calls.exists());
        let f = Fixture::new();
        assert!(
            ConversationLock::acquire(
                f.root.path(),
                None,
                Path::new(CWD),
                &SID.to_uppercase(),
                geteuid().as_raw()
            )
            .is_err()
        );
        symlink(&f.project, f.projects.join(".bettercoding-locks")).unwrap();
        assert!(
            ConversationLock::acquire(f.root.path(), None, Path::new(CWD), SID, geteuid().as_raw())
                .unwrap_err()
                .to_string()
                .contains("lock directory")
        );
    }

    #[test]
    fn fixture_child() {
        let Some(action) = std::env::var_os("BC_RESTORE_TEST_CHILD") else {
            return;
        };
        let home = PathBuf::from(std::env::var_os("HOME").unwrap());
        let config = PathBuf::from(std::env::var_os("CLAUDE_CONFIG_DIR").unwrap());
        let lock = ConversationLock::acquire(
            &home,
            Some(&config),
            Path::new(CWD),
            SID,
            geteuid().as_raw(),
        )
        .unwrap();
        match action.to_str().unwrap() {
            "lock" => {
                io::stderr().write_all(b"R").unwrap();
                let stdin = io::stdin();
                wait_readable(&stdin);
                assert_eq!(stdin.lock().read(&mut [0]).unwrap(), 0);
            }
            "restore" => lock.prepare(None, &home.join("decoder")).unwrap(),
            _ => panic!("unknown fixture action"),
        }
    }

    fn wait_readable(fd: &impl AsFd) {
        let mut fds = [PollFd::new(fd.as_fd(), PollFlags::POLLIN)];
        assert_eq!(
            poll(&mut fds, 8_000u16).unwrap(),
            1,
            "fixture pipe timed out"
        );
    }

    struct TestChild(Child, bool);

    impl TestChild {
        fn pid(&self) -> Pid {
            Pid::from_raw(self.0.id().try_into().unwrap())
        }

        fn signal_group(&self, signal: Signal) -> nix::Result<()> {
            let leader = self.pid();
            // Keep the direct child unreaped so its PID and group ID cannot be reused.
            waitid(
                Id::Pid(leader),
                WaitPidFlag::WEXITED | WaitPidFlag::WNOHANG | WaitPidFlag::WNOWAIT,
            )?;
            if getpgid(Some(leader))? != leader {
                return Err(nix::errno::Errno::EPERM);
            }
            match killpg(leader, signal) {
                Err(nix::errno::Errno::ESRCH) => Ok(()),
                result => result,
            }
        }

        fn wait_until_exit(&self) -> io::Result<bool> {
            let deadline = Instant::now() + LIMIT;
            loop {
                let status = waitid(
                    Id::Pid(self.pid()),
                    WaitPidFlag::WEXITED | WaitPidFlag::WNOHANG | WaitPidFlag::WNOWAIT,
                )?;
                if status != WaitStatus::StillAlive {
                    return Ok(true);
                }
                if Instant::now() >= deadline {
                    return Ok(false);
                }
                std::thread::yield_now();
            }
        }

        fn reap(&mut self) -> std::process::ExitStatus {
            let status = self
                .0
                .try_wait()
                .unwrap()
                .expect("fixture child exited before reap");
            self.1 = false;
            status
        }

        fn wait(&mut self) -> std::process::ExitStatus {
            assert!(
                self.wait_until_exit().unwrap(),
                "fixture child {} timed out",
                self.0.id()
            );
            self.signal_group(Signal::SIGTERM).unwrap();
            self.reap()
        }
    }

    impl Drop for TestChild {
        fn drop(&mut self) {
            if self.1 {
                self.signal_group(Signal::SIGTERM).unwrap();
                if !self.wait_until_exit().unwrap() {
                    self.signal_group(Signal::SIGKILL).unwrap();
                    assert!(
                        self.wait_until_exit().unwrap(),
                        "fixture child {} survived SIGKILL",
                        self.0.id()
                    );
                }
                self.reap();
            }
        }
    }

    fn decoder_pidfd(pid: u32, group: Pid) -> OwnedFd {
        // The pidfd stays tied to this decoder after the restore parent exits.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        assert!(fd >= 0, "{}", io::Error::last_os_error());
        let fd = unsafe { OwnedFd::from_raw_fd(fd as i32) };
        assert_eq!(
            getpgid(Some(Pid::from_raw(pid.try_into().unwrap()))),
            Ok(group)
        );
        fd
    }

    #[test]
    fn recovery_files_present_scans_every_project_without_changes() {
        fn tree(path: &Path, out: &mut Vec<(PathBuf, u64, i64, i64)>) {
            let info = fs::symlink_metadata(path).unwrap();
            out.push((path.into(), info.len(), info.mtime(), info.mtime_nsec()));
            if info.is_dir() {
                let mut entries: Vec<_> = fs::read_dir(path)
                    .unwrap()
                    .map(|entry| entry.unwrap().path())
                    .collect();
                entries.sort();
                for entry in entries {
                    tree(&entry, out);
                }
            }
        }

        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .find(|path| path.file_name() == Some(".scratch".as_ref()))
            .map_or_else(tempfile::tempdir, tempdir_in)
            .unwrap();
        let home = root.path();
        let cwd = Path::new(CWD);
        let present = || super::recovery_files_present(home, None, cwd, SID).unwrap();
        assert!(
            !present(),
            "an absent projects directory holds no recovery file"
        );

        let projects = home.join(".claude/projects");
        let other = projects.join("-another-project");
        let locks = projects.join(super::LOCK_DIR);
        for dir in [&projects.join(SLUG), &other, &locks] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(other.join(format!("{SID}.jsonl")), SOURCE).unwrap();
        fs::write(locks.join(format!("{SID}.jsonl.zst")), b"lock-dir name").unwrap();
        fs::write(
            locks.join(format!("{SID}.jsonl.zst.meta")),
            b"lock-dir name",
        )
        .unwrap();
        assert!(
            !present(),
            "a transcript alone or the lock directory is no recovery file"
        );

        let record = other.join(format!("{SID}.jsonl.zst.meta"));
        fs::write(&record, b"record").unwrap();
        assert!(present(), "a recovery record alone counts");
        fs::remove_file(&record).unwrap();

        fs::write(other.join(format!("{SID}.jsonl.zst")), b"archive").unwrap();
        let mut before = Vec::new();
        tree(home, &mut before);
        assert!(present(), "an archive in any project directory counts");
        let mut after = Vec::new();
        tree(home, &mut after);
        assert_eq!(before, after);

        assert!(matches!(
            super::recovery_files_present(home, None, cwd, &SID.to_uppercase()),
            Err(RestoreError::Refused(_))
        ));
    }
}
