use command_group::AsyncGroupChild;
#[cfg(unix)]
use tokio::time::Duration;

#[cfg(target_os = "linux")]
pub fn process_exit_status(
    child: &AsyncGroupChild,
) -> std::io::Result<Option<std::process::ExitStatus>> {
    use std::os::unix::process::ExitStatusExt;

    use nix::sys::wait::{Id, WaitPidFlag, WaitStatus, waitid};

    let pid = nix::unistd::Pid::from_raw(
        child
            .id()
            .ok_or_else(|| std::io::Error::other("process group leader missing"))? as i32,
    );
    // Keep the leader waitable so its PID cannot be reused before group shutdown.
    let status = waitid(
        Id::Pid(pid),
        WaitPidFlag::WEXITED | WaitPidFlag::WNOHANG | WaitPidFlag::WNOWAIT,
    )?;
    Ok(match status {
        WaitStatus::Exited(_, code) => Some(std::process::ExitStatus::from_raw(code << 8)),
        WaitStatus::Signaled(_, signal, core) => Some(std::process::ExitStatus::from_raw(
            signal as i32 | if core { 128 } else { 0 },
        )),
        _ => None,
    })
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn proc_stat_accepts_non_utf8_comm() {
    let stat = b"123 (worker)\xff) Z 1 123 123 0 0 0 0 0 0 0 0 0 0 0 0 0 2 0 456";
    let mut fields = proc_stat_fields(stat).unwrap();
    assert_eq!(fields.next(), Some("Z"));
    assert_eq!(fields.nth(1), Some("123"));
    assert_eq!(fields.nth(16), Some("456"));
}

#[cfg(target_os = "linux")]
fn proc_stat_fields(stat: &[u8]) -> std::io::Result<std::str::SplitWhitespace<'_>> {
    let end = stat
        .iter()
        .rposition(|&byte| byte == b')')
        .ok_or_else(|| std::io::Error::other("process stat has no comm terminator"))?;
    Ok(std::str::from_utf8(&stat[end + 1..])
        .map_err(std::io::Error::other)?
        .split_whitespace())
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn zombie_leader_does_not_hide_live_group_worker() {
    let fixture =
        tempfile::tempdir_in(std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.."))
            .unwrap();
    let root = fixture.path();
    std::fs::create_dir_all(root.join("task/124")).unwrap();
    std::fs::write(root.join("stat"), b"123 (leader) Z 1 123 123").unwrap();
    let worker = root.join("task/124/stat");
    std::fs::write(&worker, b"124 (worker) S 1 123 123").unwrap();
    assert!(live_group_task(root, 123).unwrap());
    std::fs::write(worker, b"124 (worker) Z 1 123 123").unwrap();
    assert!(!live_group_task(root, 123).unwrap());
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn unreadable_proc_entry_only_blocks_cleanup_for_a_group_member() {
    let pid = nix::unistd::getpid();
    let path = std::path::PathBuf::from(format!("/proc/{pid}"));
    let group = nix::unistd::getpgid(Some(pid)).unwrap().as_raw();
    let denied = || Err(std::io::Error::from_raw_os_error(nix::libc::EACCES));
    assert!(!live_group_task_with_stat(&path, -1, denied).unwrap());
    assert_eq!(
        live_group_task_with_stat(&path, group, denied)
            .unwrap_err()
            .raw_os_error(),
        Some(nix::libc::EACCES)
    );
}

#[cfg(target_os = "linux")]
fn live_group_task(path: &std::path::Path, group: i32) -> std::io::Result<bool> {
    live_group_task_with_stat(path, group, || std::fs::read(path.join("stat")))
}

#[cfg(target_os = "linux")]
fn live_group_task_with_stat(
    path: &std::path::Path,
    group: i32,
    read_stat: impl FnOnce() -> std::io::Result<Vec<u8>>,
) -> std::io::Result<bool> {
    let no_task = |error: &std::io::Error| {
        error.kind() == std::io::ErrorKind::NotFound
            || error.raw_os_error() == Some(nix::libc::ESRCH)
    };
    let stat = match read_stat() {
        Ok(stat) => stat,
        Err(error) if no_task(&error) => return Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            let process_group = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|pid| pid.parse().ok())
                .and_then(|pid| nix::unistd::getpgid(Some(nix::unistd::Pid::from_raw(pid))).ok());
            return if process_group.is_some_and(|pid| pid.as_raw() == group) {
                Err(error)
            } else {
                Ok(false)
            };
        }
        Err(error) => return Err(error),
    };
    let mut fields = proc_stat_fields(&stat)?;
    let state = fields.next();
    if fields.nth(1).and_then(|field| field.parse::<i32>().ok()) != Some(group) {
        return Ok(false);
    }
    if !matches!(state, Some("Z" | "X")) {
        return Ok(true);
    }
    // A thread-group leader can be a zombie while its workers still write.
    let tasks = match std::fs::read_dir(path.join("task")) {
        Ok(tasks) => tasks,
        Err(error) if no_task(&error) => return Ok(false),
        Err(error) => return Err(error),
    };
    for task in tasks {
        let stat = match std::fs::read(task?.path().join("stat")) {
            Ok(stat) => stat,
            Err(error) if no_task(&error) => continue,
            Err(error) => return Err(error),
        };
        if !matches!(proc_stat_fields(&stat)?.next(), Some("Z" | "X")) {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(target_os = "linux")]
pub async fn reap_guarded_process_group(child: &mut AsyncGroupChild) -> std::io::Result<()> {
    use command_group::{Signal, UnixChildExt};
    use nix::{errno::Errno, unistd::Pid};

    let pid = child
        .id()
        .ok_or_else(|| std::io::Error::other("process group leader missing"))? as i32;
    let leader = Pid::from_raw(pid);
    let identity = || -> std::io::Result<String> {
        let stat = std::fs::read(format!("/proc/{pid}/stat"))?;
        proc_stat_fields(&stat)?
            .nth(19)
            .map(str::to_owned)
            .ok_or_else(|| std::io::Error::other("process start identity missing"))
    };
    let start = identity()?;
    let verify = || -> std::io::Result<()> {
        process_exit_status(child)?;
        if identity()? != start || nix::unistd::getpgid(Some(leader))? != leader {
            return Err(std::io::Error::other("process group ownership changed"));
        }
        Ok(())
    };
    let signal = |signal| -> std::io::Result<()> {
        verify()?;
        match child.signal(signal) {
            Err(error) if error.raw_os_error() == Some(Errno::ESRCH as i32) => Ok(()),
            result => result,
        }
    };
    signal(Signal::SIGTERM)?;
    let live = || -> std::io::Result<bool> {
        for entry in std::fs::read_dir("/proc")? {
            let entry = entry?;
            if entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok())
                .is_none()
            {
                continue;
            }
            if live_group_task(&entry.path(), pid)? {
                return Ok(true);
            }
        }
        Ok(false)
    };
    let wait_for_group = || async {
        while live()? {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        Ok::<_, std::io::Error>(())
    };
    if tokio::time::timeout(Duration::from_secs(2), wait_for_group())
        .await
        .is_err()
    {
        signal(Signal::SIGKILL)?;
    }
    wait_for_group().await?;
    child.wait().await?;
    Ok(())
}

pub async fn kill_process_group(child: &mut AsyncGroupChild) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        // Use command_group's UnixChildExt::signal() which calls killpg()
        // with the pgid captured at spawn time. This works even after the
        // group leader has exited, unlike getpgid() which would fail.
        use command_group::{Signal, UnixChildExt};

        for sig in [Signal::SIGINT, Signal::SIGTERM, Signal::SIGKILL] {
            tracing::info!("Sending {:?} to process group", sig);
            if let Err(e) = child.signal(sig) {
                // break if the group does not exist anymore
                if e.raw_os_error() == Some(nix::libc::ESRCH) {
                    break;
                }
                tracing::warn!("Failed to send signal {:?} to process group: {}", sig, e);
            }
            if sig != Signal::SIGKILL {
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
        }
    }

    let _ = child.kill().await;
    let _ = child.wait().await;
    Ok(())
}
