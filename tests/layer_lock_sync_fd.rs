use std::fs::{self, OpenOptions};
use std::io::{Read as _, Write as _};
use std::os::unix::io::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::thread;

use temp_dir::TempDir;

const FD_COUNT: usize = 4;
const LOCK_DIR_ENV: &str = "PAKSTAK_TEST_LOCK_DIR";

// Probes the lock with an exclusive flock on a freshly opened fd.
// Returns None if the lock file does not exist yet.
fn probe_exclusive(path: &std::path::Path) -> Option<bool> {
    let file = match OpenOptions::new().read(true).write(true).open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => panic!("failed to open lock file {}: {}", path.display(), error),
    };
    let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
    if result == 0 {
        return Some(true);
    }
    let error = std::io::Error::last_os_error();
    Some(match error.raw_os_error() {
        Some(e) if e == libc::EWOULDBLOCK || e == libc::EAGAIN => false,
        _ => panic!("failed to probe lock {}: {}", path.display(), error),
    })
}

// Blocking flock(2) on `file`'s descriptor; retries on EINTR.
fn flock_blocking(file: &std::fs::File, operation: libc::c_int) {
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), operation) } == 0 {
            return;
        }
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        panic!("flock failed: {}", error);
    }
}

// The helper process takes shared flocks and then execs `bwrap` itself,
// repeating what `run` does: the same process holds the locks, clears CLOEXEC,
// and replaces its image with `bwrap`, passing each fd as --sync-fd. The parent
// test probes from outside and must never acquire any lock while the exec'd
// `bwrap` runs, and must acquire all of them after `bwrap` exits.
#[test]
fn lock_survives_exec_into_bwrap() {
    let temp_dir = TempDir::new().unwrap();
    let lock_paths: Vec<_> = (0..FD_COUNT)
        .map(|index| temp_dir.path().join(format!("lock-{index}")))
        .collect();
    for path in &lock_paths {
        fs::write(path, b"").unwrap();
    }

    let mut child = Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .arg("exec_bwrap_helper")
        .arg("--ignored")
        .env(LOCK_DIR_ENV, temp_dir.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut helper_stdin = child.stdin.take().unwrap();
    let mut helper_stderr = child.stderr.take().unwrap();

    // Wait for the helper to lock everything, then check before allowing exec.
    let mut ready = [0];
    helper_stderr.read_exact(&mut ready).unwrap();
    assert_eq!(&ready, b"R");
    for path in &lock_paths {
        assert_eq!(
            probe_exclusive(path),
            Some(false),
            "lock {} was not held before exec",
            path.display()
        );
    }
    helper_stdin.write_all(b"G").unwrap();
    helper_stdin.flush().unwrap();

    // Check every lock five times before letting the sandbox exit.
    let mut started = [0];
    helper_stderr.read_exact(&mut started).unwrap();
    assert_eq!(&started, b"S");
    for _ in 0..5 {
        for path in &lock_paths {
            assert_eq!(
                probe_exclusive(path),
                Some(false),
                "lock {} was not held after exec",
                path.display()
            );
        }
        thread::yield_now();
    }
    assert!(
        child.try_wait().unwrap().is_none(),
        "helper exited before stdin was closed"
    );
    drop(helper_stdin);

    let status = child.wait().unwrap();
    assert!(status.success());

    // Wait for `bwrap` to release every lock.
    for path in &lock_paths {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .unwrap();
        flock_blocking(&file, libc::LOCK_EX);
    }
}

#[test]
#[ignore = "helper process run by lock_survives_exec_into_bwrap"]
fn exec_bwrap_helper() {
    let Some(lock_dir) = std::env::var_os(LOCK_DIR_ENV) else {
        return;
    };
    let files: Vec<_> = (0..FD_COUNT)
        .map(|index| {
            let path = std::path::PathBuf::from(&lock_dir).join(format!("lock-{index}"));
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(path)
                .unwrap()
        })
        .collect();

    // Take all shared locks before signaling the parent.
    for file in &files {
        flock_blocking(file, libc::LOCK_SH);
    }

    // exec replaces this process with `bwrap`, like `run` does. The file handles
    // stay alive until exec and are never dropped on the success path
    let mut command = Command::new("bwrap");
    command.args(["--clearenv", "--unshare-all", "--ro-bind", "/", "/"]);

    // The fds must survive exec, so CLOEXEC has to be cleared.
    // Verify that `bwrap` holds every layer lock, not just the last fd.
    for file in &files {
        let fd = file.as_raw_fd();
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        assert_ne!(flags, -1);
        assert_eq!(
            unsafe { libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC) },
            0
        );
        command.arg("--sync-fd").arg(fd.to_string());
    }

    // Let the parent check the locks before exec.
    let mut stderr = std::io::stderr();
    stderr.write_all(b"R").unwrap();
    stderr.flush().unwrap();
    let mut go = [0];
    let mut stdin = std::io::stdin();
    stdin.read_exact(&mut go).unwrap();
    assert_eq!(&go, b"G");

    let error = command
        .args(["--", "/bin/sh", "-c", "printf S >&2 && exec /bin/cat"])
        .exec();
    panic!("exec failed: {}", error);
}
