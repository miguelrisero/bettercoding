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
    assert_eq!(proc_start_time(stat).unwrap(), "456");
}

#[cfg(target_os = "linux")]
fn proc_start_time(stat: &[u8]) -> std::io::Result<String> {
    proc_stat_fields(stat)?
        .nth(19)
        .map(str::to_owned)
        .ok_or_else(|| std::io::Error::other("process start identity missing"))
}

#[cfg(target_os = "linux")]
pub fn process_start_time(pid: u32) -> std::io::Result<String> {
    proc_start_time(&std::fs::read(format!("/proc/{pid}/stat"))?)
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
    assert_eq!(group_member_state(root, 123).unwrap(), GroupState::Live);
    std::fs::write(worker, b"124 (worker) Z 1 123 123").unwrap();
    assert_eq!(group_member_state(root, 123).unwrap(), GroupState::Zombies);
}

#[cfg(target_os = "linux")]
#[derive(Debug, PartialEq, Eq)]
enum GroupState {
    Absent,
    Zombies,
    Live,
}

#[cfg(target_os = "linux")]
fn group_member_state(path: &std::path::Path, group: i32) -> std::io::Result<GroupState> {
    let no_task = |error: &std::io::Error| {
        error.kind() == std::io::ErrorKind::NotFound
            || error.raw_os_error() == Some(nix::libc::ESRCH)
    };
    let stat = match std::fs::read(path.join("stat")) {
        Ok(stat) => stat,
        Err(error) if no_task(&error) => {
            let member = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|pid| pid.parse().ok())
                .and_then(|pid| nix::unistd::getpgid(Some(nix::unistd::Pid::from_raw(pid))).ok());
            return Ok(if member.is_some_and(|pid| pid.as_raw() == group) {
                GroupState::Live
            } else {
                GroupState::Absent
            });
        }
        Err(error) => return Err(error),
    };
    let mut fields = proc_stat_fields(&stat)?;
    let state = fields.next();
    if fields.nth(1).and_then(|field| field.parse::<i32>().ok()) != Some(group) {
        return Ok(GroupState::Absent);
    }
    if state != Some("Z") {
        return Ok(GroupState::Live);
    }
    // A thread-group leader can be a zombie while its workers still write.
    let tasks = match std::fs::read_dir(path.join("task")) {
        Ok(tasks) => tasks,
        Err(error) if no_task(&error) => return Ok(GroupState::Absent),
        Err(error) => return Err(error),
    };
    for task in tasks {
        let stat = match std::fs::read(task?.path().join("stat")) {
            Ok(stat) => stat,
            Err(error) if no_task(&error) => continue,
            Err(error) => return Err(error),
        };
        if proc_stat_fields(&stat)?.next() != Some("Z") {
            return Ok(GroupState::Live);
        }
    }
    Ok(GroupState::Zombies)
}

#[cfg(all(test, target_os = "linux"))]
#[tokio::test]
async fn clean_zombie_group_reaps_without_term_grace() {
    use command_group::AsyncCommandGroup;

    let mut child = tokio::process::Command::new("/bin/true")
        .kill_on_drop(true)
        .group_spawn()
        .unwrap();
    wait_for_zombie_leader(&child).await;
    let pid = child.id().unwrap() as i32;
    let mut reaped = None;
    {
        let mut cleanup = std::pin::pin!(reap_guarded_group(
            &mut child,
            &mut reaped,
            true,
            scan_group
        ));
        assert!(matches!(
            futures::poll!(&mut cleanup),
            std::task::Poll::Ready(Ok(()))
        ));
    }
    assert_eq!(reaped, Some(pid));
}

#[cfg(all(test, target_os = "linux"))]
#[tokio::test]
async fn denied_or_hidden_group_escalates_before_lock_release() {
    use std::{
        os::unix::{
            fs::{DirBuilderExt, MetadataExt},
            process::ExitStatusExt,
        },
        path::Path,
        process::Stdio,
    };

    use command_group::AsyncCommandGroup;
    use nix::{errno::Errno, sys::signal::kill, unistd::Pid};
    use tokio::io::{AsyncBufReadExt, BufReader};

    use crate::claude_transcript_restore::{ConversationLock, RestoreError};

    const PROC: &str = "40 31 0:28 / /proc rw,nosuid,nodev,noexec - proc proc rw";
    assert!(proc_mount_is_unrestricted(PROC));
    assert!(!proc_mount_is_unrestricted(""));
    for hidepid in [false, true] {
        let mountinfo = if hidepid {
            format!("{PROC},hidepid=invisible")
        } else {
            PROC.into()
        };
        let fixture =
            tempfile::tempdir_in(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")).unwrap();
        let root = fixture.path();
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(root.join("projects"))
            .unwrap();
        let uid = std::fs::metadata(root).unwrap().uid();
        let acquire = || {
            ConversationLock::acquire(
                root,
                Some(root),
                root,
                "11111111-1111-4111-8111-111111111111",
                uid,
            )
        };
        let lock = acquire().unwrap();
        let mut child = tokio::process::Command::new("/bin/cat")
            .current_dir(root)
            .stdin(Stdio::piped())
            .kill_on_drop(true)
            .group_spawn()
            .unwrap();
        let pid = child.id().unwrap() as i32;
        let group = Pid::from_raw(-pid);
        let mut member = tokio::process::Command::new("/bin/sh")
            .args(["-c", "trap '' TERM; echo ready; exec /bin/sleep 30"])
            .current_dir(root)
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .process_group(pid)
            .spawn()
            .unwrap();
        let mut ready = BufReader::new(member.stdout.take().unwrap()).lines();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), ready.next_line())
                .await
                .unwrap()
                .unwrap()
                .as_deref(),
            Some("ready")
        );
        drop(child.inner().stdin.take());
        tokio::time::timeout(Duration::from_secs(2), async {
            while process_exit_status(&child).unwrap().is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let mut reaped = None;
        let mut cleanup = std::pin::pin!(reap_guarded_group(
            &mut child,
            &mut reaped,
            proc_mount_is_unrestricted(&mountinfo),
            |_| {
                assert!(!hidepid, "hidepid makes the scan unreliable");
                Err(Errno::EACCES.into())
            },
        ));
        assert!(futures::poll!(&mut cleanup).is_pending());
        assert_eq!(kill(group, None), Ok(()));
        assert!(matches!(acquire(), Err(RestoreError::Busy { .. })));
        let (result, member_status) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(cleanup, member.wait())
        })
        .await
        .unwrap();
        result.unwrap();
        assert_eq!(member_status.unwrap().signal(), Some(nix::libc::SIGKILL));
        assert_eq!(kill(group, None), Err(Errno::ESRCH));
        drop(lock);
        assert!(acquire().is_ok());
    }
}

#[cfg(all(test, target_os = "linux"))]
#[tokio::test]
async fn cleanup_reads_mount_options_for_each_group() {
    use command_group::AsyncCommandGroup;

    let options = std::cell::Cell::new("rw");
    let read_mountinfo = || {
        Ok(format!(
            "40 31 0:28 / /proc rw - proc proc {}",
            options.get()
        ))
    };
    for restricted in [false, true] {
        let mut leader = tokio::process::Command::new("/bin/true")
            .kill_on_drop(true)
            .group_spawn()
            .unwrap();
        wait_for_zombie_leader(&leader).await;
        let mut reaped = None;
        let mut cleanup = std::pin::pin!(reap_guarded_group_with_mountinfo(
            &mut leader,
            &mut reaped,
            read_mountinfo,
        ));
        let first = futures::poll!(&mut cleanup);
        if restricted {
            assert!(first.is_pending());
            cleanup.await.unwrap();
        } else {
            assert!(matches!(first, std::task::Poll::Ready(Ok(()))));
        }
        options.set("rw,hidepid=2");
    }
}

#[cfg(all(test, target_os = "linux"))]
#[tokio::test]
async fn zombie_with_another_parent_does_not_keep_the_lock() {
    use std::{
        os::unix::fs::{DirBuilderExt, MetadataExt},
        path::Path,
        process::Stdio,
    };

    use command_group::AsyncCommandGroup;
    use nix::{sys::signal::kill, unistd::Pid};
    use tokio::io::{AsyncBufReadExt, BufReader};

    use crate::claude_transcript_restore::{ConversationLock, RestoreError};

    let fixture =
        tempfile::tempdir_in(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..")).unwrap();
    let root = fixture.path();
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(root.join("projects"))
        .unwrap();
    let uid = std::fs::metadata(root).unwrap().uid();
    let acquire = || {
        ConversationLock::acquire(
            root,
            Some(root),
            root,
            "11111111-1111-4111-8111-111111111111",
            uid,
        )
    };
    let lock = acquire().unwrap();
    let mut leader = tokio::process::Command::new("/bin/cat")
        .stdin(Stdio::piped())
        .kill_on_drop(true)
        .group_spawn()
        .unwrap();
    let group = leader.id().unwrap() as i32;
    let mut parent = tokio::process::Command::new("python3")
        .args([
            "-I",
            "-c",
            r#"
import os, sys
pid = os.fork()
if pid == 0:
    os.setpgid(0, int(sys.argv[1]))
    os._exit(0)
result = os.waitid(os.P_PID, pid, os.WEXITED | os.WNOWAIT)
print(pid if result.si_status == 0 else 0, flush=True)
try:
    sys.stdin.buffer.read(1)
finally:
    os.waitpid(pid, 0)
"#,
        ])
        .arg(group.to_string())
        .current_dir(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    // Closing the gate lets the other parent reap its zombie.
    let gate = parent.stdin.take().unwrap();
    let mut output = BufReader::new(parent.stdout.take().unwrap()).lines();
    let pid: u32 = tokio::time::timeout(Duration::from_secs(2), output.next_line())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
        .parse()
        .unwrap();
    assert!(pid > 0);
    let stat = std::fs::read(format!("/proc/{pid}/stat")).unwrap();
    let mut fields = proc_stat_fields(&stat).unwrap();
    assert_eq!(fields.next(), Some("Z"));
    assert_eq!(
        fields.next().unwrap().parse::<u32>().unwrap(),
        parent.id().unwrap()
    );
    drop(leader.inner().stdin.take());
    wait_for_zombie_leader(&leader).await;
    assert!(matches!(acquire(), Err(RestoreError::Busy { .. })));
    let result = reap_guarded_group(&mut leader, &mut None, true, scan_group).await;
    let group_still_exists = kill(Pid::from_raw(-group), None);
    let lock_available = result.is_ok() && {
        drop(lock);
        acquire().is_ok()
    };
    drop(gate);
    assert!(parent.wait().await.unwrap().success());
    result.unwrap();
    assert_eq!(group_still_exists, Ok(()));
    assert!(lock_available);
}

#[cfg(all(test, target_os = "linux"))]
async fn wait_for_zombie_leader(child: &AsyncGroupChild) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while process_exit_status(child).unwrap().is_none() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}

#[cfg(target_os = "linux")]
fn proc_mount_is_unrestricted(mountinfo: &str) -> bool {
    let mut mounts = mountinfo.lines().filter_map(|line| {
        let (mount, fs) = line.split_once(" - ")?;
        let mut mount = mount.split_whitespace();
        (mount.nth(4)? == "/proc").then(|| (mount.next(), fs.split_whitespace()))
    });
    let Some((Some(options), mut fs)) = mounts.next() else {
        return false;
    };
    mounts.next().is_none()
        && fs.next() == Some("proc")
        && fs.nth(1).is_some_and(|super_options| {
            !options
                .split(',')
                .chain(super_options.split(','))
                .any(|opt| opt == "hidepid" || opt.starts_with("hidepid="))
        })
}

#[cfg(target_os = "linux")]
fn scan_group(group: i32) -> std::io::Result<GroupState> {
    let mut state = GroupState::Absent;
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
        match group_member_state(&entry.path(), group)? {
            GroupState::Live => return Ok(GroupState::Live),
            GroupState::Zombies => state = GroupState::Zombies,
            GroupState::Absent => {}
        }
    }
    Ok(state)
}

#[cfg(target_os = "linux")]
fn probe_group_exit(
    group: nix::unistd::Pid,
    reliable_scan: &mut bool,
    scan: impl Fn(i32) -> std::io::Result<GroupState>,
) -> std::io::Result<bool> {
    use nix::{errno::Errno, sys::signal::kill};

    match kill(group, None) {
        Err(Errno::ESRCH) => return Ok(true),
        Ok(()) if *reliable_scan => match scan(-group.as_raw()) {
            Ok(GroupState::Zombies) => return Ok(true),
            Ok(GroupState::Live | GroupState::Absent) => {}
            Err(_) => *reliable_scan = false,
        },
        Ok(()) => {}
        Err(Errno::EPERM) => *reliable_scan = false,
        Err(error) => return Err(error.into()),
    }
    Ok(false)
}

#[cfg(target_os = "linux")]
// Probe only; safe both while the leader pins the group and after reap.
pub(crate) fn wait_for_group_exit(leader: nix::unistd::Pid) -> std::io::Result<bool> {
    use std::time::{Duration, Instant};

    if leader.as_raw() <= 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid group leader",
        ));
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut reliable_scan = std::fs::read_to_string("/proc/self/mountinfo")
        .is_ok_and(|mountinfo| proc_mount_is_unrestricted(&mountinfo));
    let group = nix::unistd::Pid::from_raw(-leader.as_raw());
    loop {
        if probe_group_exit(group, &mut reliable_scan, scan_group)? {
            return Ok(true);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(false);
        }
        std::thread::sleep(remaining.min(Duration::from_millis(25)));
    }
}

#[cfg(target_os = "linux")]
pub async fn reap_guarded_process_group(
    child: &mut AsyncGroupChild,
    reaped_group: &mut Option<i32>,
) -> std::io::Result<()> {
    reap_guarded_group_with_mountinfo(child, reaped_group, || {
        std::fs::read_to_string("/proc/self/mountinfo")
    })
    .await
}

#[cfg(target_os = "linux")]
async fn reap_guarded_group_with_mountinfo(
    child: &mut AsyncGroupChild,
    reaped_group: &mut Option<i32>,
    mountinfo: impl FnOnce() -> std::io::Result<String>,
) -> std::io::Result<()> {
    let unrestricted = mountinfo().is_ok_and(|mountinfo| proc_mount_is_unrestricted(&mountinfo));
    reap_guarded_group(child, reaped_group, unrestricted, scan_group).await
}

#[cfg(target_os = "linux")]
async fn reap_guarded_group(
    child: &mut AsyncGroupChild,
    reaped_group: &mut Option<i32>,
    unrestricted_proc: bool,
    scan: impl Fn(i32) -> std::io::Result<GroupState>,
) -> std::io::Result<()> {
    use command_group::{Signal, UnixChildExt};
    use nix::{errno::Errno, unistd::Pid};

    let mut reliable_scan = unrestricted_proc;
    let deadline;
    let pid = if let Some(pid) = *reaped_group {
        deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        pid
    } else {
        let pid = child
            .id()
            .ok_or_else(|| std::io::Error::other("process group leader missing"))?
            as i32;
        let leader = Pid::from_raw(pid);
        let identity = || process_start_time(pid as u32);
        let start = identity()?;
        let verify = || -> std::io::Result<bool> {
            let exited = process_exit_status(child)?.is_some();
            if identity()? != start || nix::unistd::getpgid(Some(leader))? != leader {
                return Err(std::io::Error::other("process group ownership changed"));
            }
            Ok(exited)
        };
        let signal = |signal| -> std::io::Result<()> {
            verify()?;
            match child.signal(signal) {
                Err(error) if error.raw_os_error() == Some(Errno::ESRCH as i32) => Ok(()),
                result => result,
            }
        };
        let exited = verify()?;
        let clean_scan = reliable_scan
            && match scan(pid) {
                Ok(GroupState::Zombies) => true,
                Ok(GroupState::Live | GroupState::Absent) => false,
                Err(_) => {
                    reliable_scan = false;
                    false
                }
            };
        if !exited || !clean_scan {
            signal(Signal::SIGTERM)?;
            tokio::time::sleep(Duration::from_secs(2)).await;
            signal(Signal::SIGKILL)?;
        }
        deadline = tokio::time::Instant::now() + Duration::from_secs(2);
        tokio::time::timeout_at(deadline, child.inner().wait())
            .await
            .map_err(|_| {
                std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "process group leader did not exit",
                )
            })??;
        *reaped_group = Some(pid);
        pid
    };

    // After reap, the group ID can be reused. Only probe it; never signal it again.
    let group = Pid::from_raw(-pid);
    tokio::time::timeout_at(deadline, async {
        loop {
            if probe_group_exit(group, &mut reliable_scan, &scan)? {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "process group still exists after leader reap",
        )
    })?
}

#[cfg(target_os = "linux")]
/// Check for group exit after reaping the leader, without sending a signal.
pub fn reaped_process_group_gone(group: i32) -> bool {
    use nix::{errno::Errno, sys::signal::kill, unistd::Pid};

    group > 0 && kill(Pid::from_raw(-group), None) == Err(Errno::ESRCH)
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
