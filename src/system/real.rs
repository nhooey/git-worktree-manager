//! The system the binary runs on.

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use jiff::Timestamp;
use jiff::tz::TimeZone;

use super::{Completed, Failure, FileId, FileKind, Metadata, System, is_inside, real_path};
use crate::environment::Environment;
use crate::names::PROGRAM;
use crate::time::parse_lstart;

/// The variables every command runs with: no prompt for credentials, and
/// messages and dates in English.
const QUIET_ENGLISH: [(&str, &str); 2] = [("GIT_TERMINAL_PROMPT", "0"), ("LC_ALL", "C")];

pub struct Real {
    environment: Environment,
}

impl Real {
    /// The system, with the environment the process started with.
    pub fn new(environment: Environment) -> Self {
        Self { environment }
    }
}

fn io_detail(error: &io::Error, path: &Path) -> String {
    format!("{}: {error}", path.display())
}

/// A read of `path` that failed.
fn unreadable(error: &io::Error, path: &Path) -> Failure {
    Failure::unreadable(io_detail(error, path))
        .with_permission_denied(error.kind() == io::ErrorKind::PermissionDenied)
}

/// A change to `path` that failed.
fn step_failed(error: &io::Error, path: &Path) -> Failure {
    Failure::step_failed(io_detail(error, path))
        .with_permission_denied(error.kind() == io::ErrorKind::PermissionDenied)
}

fn exit_code(status: std::process::ExitStatus) -> i32 {
    status
        .code()
        .or_else(|| status.signal().map(|signal| -signal))
        .unwrap_or(-1)
}

/// The variables that point git at a repository, as `git rev-parse
/// --local-env-vars` lists them. A hook inherits some of them, and they
/// would win over the repository a `git` child, or the program started
/// detached, is given: an inherited `GIT_OBJECT_DIRECTORY` would let the
/// compare pass find in the clone the objects the backup lacks.
const GIT_LOCAL_VARIABLES: [&str; 15] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_OBJECT_DIRECTORY",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_GRAFT_FILE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_REPLACE_REF_BASE",
    "GIT_PREFIX",
    "GIT_SHALLOW_FILE",
    "GIT_COMMON_DIR",
];

/// The variables that move git's global and system configuration files,
/// which the program's own reads don't follow.
const GIT_CONFIG_FILE_VARIABLES: [&str; 3] = [
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_SYSTEM",
    "GIT_CONFIG_NOSYSTEM",
];

/// The variables a `git` child, or the program started detached, runs
/// without, so it reads the repository and configuration the program
/// reads.
fn cleared() -> impl Iterator<Item = &'static str> {
    GIT_LOCAL_VARIABLES
        .into_iter()
        .chain(GIT_CONFIG_FILE_VARIABLES)
}

/// `program` in `dir`, without the variables `unset`.
fn run_in<'a>(
    dir: &Path,
    program: &OsStr,
    args: &[OsString],
    unset: impl IntoIterator<Item = &'a str>,
) -> io::Result<Completed> {
    unset
        .into_iter()
        .fold(Command::new(program), |mut command, name| {
            command.env_remove(name);
            command
        })
        .args(args)
        .current_dir(dir)
        .envs(QUIET_ENGLISH)
        .stdin(Stdio::null())
        .output()
        .map(|output| Completed {
            code: exit_code(output.status),
            stdout: output.stdout,
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        })
}

/// `git` in `dir`, on the repository there whatever the environment says,
/// without optional locks and with paths unquoted.
fn run_git(dir: &Path, args: &[OsString]) -> io::Result<Completed> {
    let args: Vec<OsString> = ["--no-optional-locks", "-c", "core.quotePath=false"]
        .into_iter()
        .map(OsString::from)
        .chain(args.iter().cloned())
        .collect();
    run_in(dir, OsStr::new("git"), &args, cleared())
}

static TMP_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Timeout for probing whether a local nREPL port is listening on loopback.
const LOOPBACK_PROBE_TIMEOUT: Duration = Duration::from_millis(50);

fn probe_loopback_addr(addr: SocketAddr) -> Result<bool, io::Error> {
    match TcpStream::connect_timeout(&addr, LOOPBACK_PROBE_TIMEOUT) {
        Ok(_stream) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => Ok(false),
        Err(error) => Err(error),
    }
}

/// Creates `path` and any missing ancestors without masking `EPERM`/`EACCES`
/// as `EEXIST` (`File exists (os error 17)`).
///
/// `std::fs::create_dir_all` calls `mkdir(path)` first and, on `AlreadyExists`,
/// checks `path.is_dir()`, which swallows errors from `stat(path)`. Inside a
/// macOS sandbox, `mkdir` on an existing denied directory can return `EEXIST`
/// while `stat` returns `EPERM`, turning `EPERM` into `File exists (os error 17)`.
/// Checking metadata before recursing and propagating metadata errors after
/// `AlreadyExists` preserves the underlying permission error.
fn ensure_dir_with(
    path: &Path,
    is_dir: &dyn Fn(&Path) -> io::Result<bool>,
    mkdir: &dyn Fn(&Path) -> io::Result<()>,
) -> Result<(), (PathBuf, io::Error)> {
    if path.as_os_str().is_empty() {
        return Ok(());
    }
    match is_dir(path) {
        Ok(true) => return Ok(()),
        Ok(false) => {
            return Err((
                path.to_path_buf(),
                io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "path exists and is not a directory",
                ),
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err((path.to_path_buf(), error)),
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        ensure_dir_with(parent, is_dir, mkdir)?;
    }
    match mkdir(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => match is_dir(path) {
            Ok(true) => Ok(()),
            Err(meta_error) if meta_error.kind() != io::ErrorKind::NotFound => {
                Err((path.to_path_buf(), meta_error))
            }
            _ => Err((path.to_path_buf(), error)),
        },
        Err(error) => Err((path.to_path_buf(), error)),
    }
}

fn ensure_dir(path: &Path) -> Result<(), Failure> {
    ensure_dir_with(path, &|p| fs::metadata(p).map(|meta| meta.is_dir()), &|p| {
        fs::create_dir(p)
    })
    .map_err(|(at, error)| step_failed(&error, &at))
}

fn make_parent(path: &Path) -> Result<(), Failure> {
    path.parent().map_or(Ok(()), |parent| {
        if parent.as_os_str().is_empty() {
            Ok(())
        } else {
            ensure_dir(parent)
        }
    })
}

/// Atomically writes `bytes` to `path` via a sibling temporary file and
/// `fs::rename`, applying `mode` before the rename when given (or preserving
/// an existing regular file's mode). Non-regular existing targets (such as
/// FIFOs) are written directly so they are not replaced.
fn write_file_atomic(path: &Path, bytes: &[u8], mode: Option<u32>) -> Result<(), Failure> {
    make_parent(path)?;
    let existing_regular_mode = match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_file() => Some(meta.mode() & 0o777),
        _ => None,
    };
    if let Ok(meta) = fs::metadata(path)
        && !meta.is_file()
    {
        fs::write(path, bytes).map_err(|error| step_failed(&error, path))?;
        if let Some(bits) = mode {
            fs::set_permissions(path, fs::Permissions::from_mode(bits))
                .map_err(|error| step_failed(&error, path))?;
        }
        return Ok(());
    }
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let name = path.file_name().ok_or_else(|| {
        Failure::step_failed(format!("{}: path has no file name", path.display()))
    })?;
    let pid = std::process::id();
    let mut created = None;
    for _ in 0..64 {
        let seq = TMP_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let mut tmp_name = OsString::from(".");
        tmp_name.push(name);
        tmp_name.push(format!(".tmp.{pid}.{seq}"));
        let tmp_path = parent.join(tmp_name);
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)
        {
            Ok(file) => {
                created = Some((tmp_path, file));
                break;
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(step_failed(&error, path)),
        }
    }
    let (tmp_path, mut file) = created.ok_or_else(|| {
        Failure::step_failed(format!(
            "{}: could not allocate temporary file",
            path.display()
        ))
    })?;
    let target_mode = mode.or(existing_regular_mode);
    let finish = (|| -> io::Result<()> {
        file.write_all(bytes)?;
        if let Some(bits) = target_mode {
            file.set_permissions(fs::Permissions::from_mode(bits))?;
        }
        drop(file);
        fs::rename(&tmp_path, path)
    })();
    if let Err(error) = finish {
        let _ = fs::remove_file(&tmp_path);
        return Err(step_failed(&error, path));
    }
    Ok(())
}

/// The lock file at `path`, opened to take `flock` on, and made with its
/// folder when missing.
fn lock_file(path: &Path) -> Result<fs::File, Failure> {
    make_parent(path)?;
    fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .map_err(|error| step_failed(&error, path))
}

/// Writes each chunk in one `write`, stopping at the first that fails. A
/// short write's rest is written before the failure is reported, so the
/// next line appended never joins a line cut short.
pub(super) fn write_chunks(
    out: &mut impl Write,
    path: &Path,
    chunks: &[&[u8]],
) -> Result<(), Failure> {
    chunks.iter().try_for_each(|chunk| match out.write(chunk) {
        Ok(written) if written == chunk.len() => Ok(()),
        Ok(written) => Err(Failure::step_failed(format!(
            "{}: wrote {written} of {} bytes in one write, the rest {}",
            path.display(),
            chunk.len(),
            match out.write_all(&chunk[written..]) {
                Ok(()) => "after it".to_owned(),
                Err(error) => format!("not: {error}"),
            }
        ))),
        Err(error) => Err(step_failed(&error, path)),
    })
}

/// A held `flock`, released when dropped. The file is opened close-on-exec,
/// but a child forked at that moment holds a copy of its descriptor until
/// it execs, and closing ours alone would leave the lock with that copy;
/// unlocking releases it whatever copies remain.
pub struct Held(fs::File);

impl Drop for Held {
    fn drop(&mut self) {
        // Closing the file releases the lock as well once every copy closes.
        let _ = self.0.unlock();
    }
}

impl System for Real {
    type Held = Held;

    fn environment(&self) -> &Environment {
        &self.environment
    }

    fn now(&self) -> Timestamp {
        Timestamp::now()
    }

    fn time_zone(&self) -> TimeZone {
        TimeZone::system()
    }

    fn current_dir(&self) -> Result<PathBuf, Failure> {
        std::env::current_dir().map_err(|error| unreadable(&error, Path::new(".")))
    }

    fn executable(&self) -> Result<PathBuf, Failure> {
        std::env::current_exe().map_err(|error| unreadable(&error, Path::new(PROGRAM)))
    }

    fn pid(&self) -> u32 {
        std::process::id()
    }

    fn stdin(&self) -> Result<Vec<u8>, Failure> {
        let mut bytes = Vec::new();
        io::stdin()
            .lock()
            .read_to_end(&mut bytes)
            .map(|_| bytes)
            .map_err(|error| Failure::unreadable(format!("standard input: {error}")))
    }

    fn git(&self, dir: &Path, args: &[OsString]) -> Result<Completed, Failure> {
        run_git(dir, args).map_err(|error| unreadable(&error, Path::new("git")))
    }

    fn process_start(&self, pid: u32) -> Result<Option<Timestamp>, Failure> {
        let done = run_in(
            Path::new("/"),
            OsStr::new("ps"),
            &super::args(["-o", "lstart=", "-p", &pid.to_string()]),
            [],
        )
        .map_err(|error| unreadable(&error, Path::new("ps")))?;
        // `ps` exits 1 when no process has the pid.
        Ok(done
            .success()
            .then(|| parse_lstart(&String::from_utf8_lossy(&done.stdout), &self.time_zone()))
            .flatten())
    }

    fn loopback_port_listening(&self, port: u16) -> Option<bool> {
        let v4 = SocketAddr::from(([127, 0, 0, 1], port));
        match probe_loopback_addr(v4) {
            Ok(true) => return Some(true),
            Ok(false) => {}
            Err(_) => return None,
        }
        let v6 = SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], port));
        match probe_loopback_addr(v6) {
            Ok(true) => Some(true),
            Ok(false) => Some(false),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::AddrNotAvailable
                        | io::ErrorKind::NetworkUnreachable
                        | io::ErrorKind::HostUnreachable
                ) =>
            {
                Some(false)
            }
            Err(_) => None,
        }
    }

    fn read_file(&self, path: &Path) -> Result<Option<Vec<u8>>, Failure> {
        match fs::read(path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(unreadable(&error, path)),
        }
    }

    fn metadata(&self, path: &Path) -> Result<Option<Metadata>, Failure> {
        match fs::symlink_metadata(path) {
            Ok(meta) => Ok(Some(Metadata {
                kind: match meta.file_type() {
                    kind if kind.is_symlink() => FileKind::Symlink,
                    kind if kind.is_dir() => FileKind::Dir,
                    kind if kind.is_file() => FileKind::File,
                    _ => FileKind::Other,
                },
                size: meta.len(),
                modified: meta
                    .modified()
                    .ok()
                    .and_then(|at| Timestamp::try_from(at).ok()),
                executable: meta.mode() & 0o111 != 0,
            })),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(unreadable(&error, path)),
        }
    }

    fn file_id(&self, path: &Path) -> Result<Option<FileId>, Failure> {
        match fs::metadata(path) {
            Ok(meta) => Ok(Some(FileId {
                device: meta.dev(),
                inode: meta.ino(),
            })),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(unreadable(&error, path)),
        }
    }

    fn read_link(&self, path: &Path) -> Result<Option<PathBuf>, Failure> {
        match fs::read_link(path) {
            Ok(target) => Ok(Some(target)),
            // Not a link, or nothing there.
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::InvalidInput
                ) =>
            {
                Ok(None)
            }
            Err(error) => Err(unreadable(&error, path)),
        }
    }

    fn list_dir(&self, path: &Path) -> Result<Vec<OsString>, Failure> {
        let names: Result<Vec<OsString>, io::Error> = fs::read_dir(path)
            .and_then(|entries| entries.map(|entry| entry.map(|e| e.file_name())).collect());
        names
            .map(|names| {
                let sorted: std::collections::BTreeSet<OsString> = names.into_iter().collect();
                sorted.into_iter().collect()
            })
            .map_err(|error| unreadable(&error, path))
    }

    fn real_path(&self, path: &Path) -> Result<PathBuf, Failure> {
        self.current_dir().map(|dir| real_path(path, &dir))
    }

    fn free_bytes(&self, path: &Path) -> Result<u64, Failure> {
        rustix::fs::statvfs(path)
            .map(|stats| stats.f_bavail.saturating_mul(stats.f_frsize))
            .map_err(|error| unreadable(&error.into(), path))
    }

    fn volume(&self, path: &Path) -> Result<u64, Failure> {
        fs::metadata(path)
            .map(|meta| meta.dev())
            .map_err(|error| unreadable(&error, path))
    }

    fn git_act(&mut self, dir: &Path, args: &[OsString]) -> Result<Completed, Failure> {
        run_git(dir, args).map_err(|error| step_failed(&error, Path::new("git")))
    }

    fn run(
        &mut self,
        dir: &Path,
        program: &OsStr,
        args: &[OsString],
    ) -> Result<Completed, Failure> {
        run_in(dir, program, args, []).map_err(|error| step_failed(&error, Path::new(program)))
    }

    fn spawn_detached(
        &mut self,
        dir: &Path,
        program: &Path,
        args: &[OsString],
        env: &[(String, String)],
    ) -> Result<(), Failure> {
        cleared()
            .fold(Command::new(program), |mut command, name| {
                command.env_remove(name);
                command
            })
            .args(args)
            .current_dir(dir)
            .envs(env.iter().map(|(name, value)| (name, value)))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .map(drop)
            .map_err(|error| step_failed(&error, program))
    }

    fn write_file(&mut self, path: &Path, bytes: &[u8]) -> Result<(), Failure> {
        write_file_atomic(path, bytes, None)
    }

    fn write_executable(&mut self, path: &Path, bytes: &[u8]) -> Result<(), Failure> {
        // u=rwx,go=rx
        write_file_atomic(path, bytes, Some(0o755))
    }

    fn create_dir(&mut self, path: &Path) -> Result<(), Failure> {
        ensure_dir(path)
    }

    fn copy_new(&mut self, from: &Path, to: &Path) -> Result<(), Failure> {
        make_parent(to)?;
        let bytes = fs::read(from).map_err(|error| unreadable(&error, from))?;
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(to)
            .and_then(|mut file| file.write_all(&bytes))
            .map_err(|error| step_failed(&error, to))
    }

    fn rename(&mut self, from: &Path, to: &Path) -> Result<(), Failure> {
        make_parent(to)?;
        fs::rename(from, to).map_err(|error| step_failed(&error, to))
    }

    fn symlink(&mut self, target: &Path, link: &Path) -> Result<(), Failure> {
        make_parent(link)?;
        std::os::unix::fs::symlink(target, link).map_err(|error| step_failed(&error, link))
    }

    fn append(&mut self, path: &Path, line: &[u8]) -> Result<(), Failure> {
        make_parent(path)?;
        let written = fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(path)
            .and_then(|mut file| file.write(line))
            .map_err(|error| step_failed(&error, path))?;
        if written == line.len() {
            Ok(())
        } else {
            Err(Failure::step_failed(format!(
                "{}: wrote {written} of {} bytes",
                path.display(),
                line.len()
            )))
        }
    }

    fn append_chunks(&mut self, path: &Path, chunks: &[&[u8]]) -> Result<(), Failure> {
        make_parent(path)?;
        let mut file = fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(path)
            .map_err(|error| step_failed(&error, path))?;
        write_chunks(&mut file, path, chunks)
    }

    fn remove(&mut self, path: &Path, inside: &Path) -> Result<bool, Failure> {
        let (resolved, folder) = (self.real_path(path)?, self.real_path(inside)?);
        // The link itself goes, not what it points at, so the guard is on
        // the folder that holds it.
        let held = match fs::symlink_metadata(path) {
            Ok(meta) if meta.is_symlink() => path
                .parent()
                .map(|parent| self.real_path(parent))
                .transpose()?
                .zip(path.file_name())
                .map(|(parent, name)| parent.join(name)),
            _ => Some(resolved),
        };
        match held {
            Some(target) if is_inside(&target, &folder) && target != folder => {
                let gone = |result: io::Result<()>| {
                    result.map(|()| true).map_err(|e| step_failed(&e, path))
                };
                match fs::symlink_metadata(path) {
                    Ok(meta) if meta.is_dir() => gone(fs::remove_dir_all(path)),
                    Ok(_) => gone(fs::remove_file(path)),
                    Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
                    Err(error) => Err(unreadable(&error, path)),
                }
            }
            _ => Err(Failure::step_failed(format!(
                "refusing to delete {} outside {}",
                path.display(),
                inside.display()
            ))),
        }
    }

    fn lock(&mut self, path: &Path) -> Result<Option<Self::Held>, Failure> {
        let file = lock_file(path)?;
        match file.try_lock() {
            Ok(()) => Ok(Some(Held(file))),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(error)) => Err(step_failed(&error, path)),
        }
    }

    fn wait_lock(&mut self, path: &Path) -> Result<Self::Held, Failure> {
        let file = lock_file(path)?;
        file.lock()
            .map(|()| Held(file))
            .map_err(|error| step_failed(&error, path))
    }

    fn print(&mut self, text: &str) -> Result<(), Failure> {
        let mut out = io::stdout().lock();
        match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
            Err(error) if error.kind() != io::ErrorKind::BrokenPipe => {
                Err(Failure::step_failed(format!("standard output: {error}")))
            }
            _ => Ok(()),
        }
    }

    fn warn(&mut self, message: &str) {
        // Nothing is left to report a failure to write standard error to.
        let _ = writeln!(io::stderr(), "{PROGRAM}: {message}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_the_local_variables_are_gits() {
        let listed = run_in(
            Path::new("/"),
            OsStr::new("git"),
            &super::super::args(["rev-parse", "--local-env-vars"]),
            [],
        )
        .expect("git runs");
        let listed = String::from_utf8_lossy(&listed.stdout).into_owned();
        let set = |names: Vec<&str>| -> std::collections::BTreeSet<String> {
            names.into_iter().map(str::to_owned).collect()
        };
        assert_eq!(
            set(listed.lines().collect()),
            set(GIT_LOCAL_VARIABLES.to_vec())
        );
    }

    #[test]
    fn test_write_file_and_executable_are_atomic_with_no_leftover_temps() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut system = Real::new(Environment::default());

        let file_path = dir.path().join("last-sweep.json");
        system.write_file(&file_path, b"{\"v\":1}\n").unwrap();
        assert_eq!(fs::read(&file_path).unwrap(), b"{\"v\":1}\n");

        // Replace existing file atomically.
        system.write_file(&file_path, b"{\"v\":2}\n").unwrap();
        assert_eq!(fs::read(&file_path).unwrap(), b"{\"v\":2}\n");

        let exec_path = dir.path().join("post-checkout");
        system
            .write_executable(&exec_path, b"#!/bin/sh\nexit 0\n")
            .unwrap();
        assert_eq!(fs::read(&exec_path).unwrap(), b"#!/bin/sh\nexit 0\n");
        let mode = fs::metadata(&exec_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755);

        // Replace existing executable file atomically.
        system
            .write_executable(&exec_path, b"#!/bin/sh\necho hi\n")
            .unwrap();
        assert_eq!(fs::read(&exec_path).unwrap(), b"#!/bin/sh\necho hi\n");
        let mode_after = fs::metadata(&exec_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode_after, 0o755);

        // Only the two target files exist; no temp files were left behind.
        let mut entries: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        entries.sort();
        assert_eq!(entries, vec!["last-sweep.json", "post-checkout"]);
    }

    #[test]
    fn test_ensure_dir_does_not_mask_eperm_as_already_exists() {
        // Case 1: existing directory denied by sandbox where stat returns EPERM.
        let target = Path::new("/sandbox/denied/state");
        let err = ensure_dir_with(target, &|_| Err(io::Error::from_raw_os_error(1)), &|_| {
            Err(io::Error::from_raw_os_error(17))
        })
        .expect_err("EPERM must be preserved");
        assert_eq!(err.0, target);
        assert_eq!(err.1.kind(), io::ErrorKind::PermissionDenied);

        // Case 2: initial metadata returns NotFound, mkdir races with EEXIST,
        // and follow-up metadata returns EPERM.
        let calls = std::cell::Cell::new(0u8);
        let err = ensure_dir_with(
            Path::new("leaf"),
            &|_| {
                let n = calls.get();
                calls.set(n + 1);
                if n == 0 {
                    Err(io::Error::new(io::ErrorKind::NotFound, "missing"))
                } else {
                    Err(io::Error::from_raw_os_error(1))
                }
            },
            &|_| Err(io::Error::from_raw_os_error(17)),
        )
        .expect_err("follow-up EPERM must not be masked by EEXIST");
        assert_eq!(err.1.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn test_loopback_port_listening_detects_bound_and_unbound_ports() {
        let system = Real::new(Environment::default());
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
        let port = listener.local_addr().expect("local addr").port();
        assert_eq!(system.loopback_port_listening(port), Some(true));
        drop(listener);
        assert_eq!(system.loopback_port_listening(port), Some(false));
    }
}
