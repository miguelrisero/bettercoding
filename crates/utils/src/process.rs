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

#[cfg(target_os = "linux")]
pub async fn reap_guarded_process_group(child: &mut AsyncGroupChild) -> std::io::Result<()> {
    use command_group::{Signal, UnixChildExt};
    use nix::{errno::Errno, unistd::Pid};

    let pid = child
        .id()
        .ok_or_else(|| std::io::Error::other("process group leader missing"))? as i32;
    let leader = Pid::from_raw(pid);
    let identity = || -> std::io::Result<String> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat"))?;
        stat.rsplit_once(')')
            .and_then(|(_, fields)| fields.split_whitespace().nth(19))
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
            let stat = match std::fs::read(entry.path().join("stat")) {
                Ok(stat) => stat,
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
                    ) =>
                {
                    continue;
                }
                Err(error) if error.raw_os_error() == Some(Errno::ESRCH as i32) => continue,
                Err(error) => return Err(error),
            };
            if let Some(end) = stat.iter().rposition(|&byte| byte == b')') {
                let mut fields = std::str::from_utf8(&stat[end + 1..])
                    .map_err(std::io::Error::other)?
                    .split_whitespace();
                if !matches!(fields.next(), Some("Z" | "X"))
                    && fields.nth(1).and_then(|group| group.parse::<i32>().ok()) == Some(pid)
                {
                    return Ok(true);
                }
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
