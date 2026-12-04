use anyhow::{Result, anyhow};
use bincode::Encode;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, BufWriter, Error as IoError, ErrorKind, Read, Write};
use std::iter;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command as ShellCommand, Stdio};
use std::thread::{self, JoinHandle};
use zstd::Encoder;

use crate::config::{BUFFER_SIZE, COMPRESSION_LEVEL, Config, EXCLUDED_VARIABLES, STRACE_COMMAND, TRACE_FILE};
use crate::ops;
use crate::ops::thread::{AlwaysReady, ReadySignal};

#[derive(Clone, Debug)]
pub(crate) struct Command {
    pub(crate) name: String,
    pub(crate) arguments: Vec<String>,
    pub(crate) environment: BTreeMap<String, String>,
    pub(crate) hash: u64,
    /// Inherited fds above 2 (not close-on-exec, not cargo's jobserver).
    pub(crate) inherited_descriptors: Vec<i32>,
    pub(crate) standard_tool: bool,
}

impl Command {
    pub(crate) fn join_string(&self) -> Result<String> {
        Ok(shlex::try_join(self.join_sequence())?)
    }

    pub(crate) fn join_sequence(&self) -> impl Iterator<Item = &str> {
        iter::once(self.name.as_str()).chain(self.arguments.iter().map(String::as_str))
    }
}

#[derive(Clone, Debug, Encode)]
struct CommandKey<'c> {
    name: &'c str,
    arguments: &'c [String],
    environment: &'c BTreeMap<String, String>,
    working_directory: &'c [u8],
    executable: Option<ExecutableState>,
}

#[derive(Clone, Debug, Encode)]
struct ExecutableState {
    path_bytes: Vec<u8>,
    // Set with --hash-dependencies (inode/ctime/mtime are then zero).
    content_hash: Option<u64>,
    // Overlay mounts can assign a different device number to the same executable.
    inode: u64,
    changed_sec: i64,
    changed_nsec: i64,
    modified_sec: i64,
    modified_nsec: i64,
    size: u64,
    mode: u32,
}

#[derive(Debug)]
pub(crate) struct Runtime {
    pub(crate) kind: RuntimeType,
    pub(crate) stdout_file: PathBuf,
    pub(crate) stderr_file: PathBuf,
    pub(crate) effect_gate: Option<std::sync::Arc<crate::effect_gate::EffectGate>>,
    pub(crate) snapshot_directory: Option<PathBuf>,
    /// Live eBPF-daemon registration (daemon observe backend only): set at spawn
    /// time, consumed at trace-parse time to collect the command's dependencies.
    pub(crate) daemon_session: std::cell::RefCell<Option<observe_core::DaemonSession>>,
}

impl Runtime {
    /// Temporary file this run hands the child Observe for its debug output,
    /// sitting beside the (unique-per-run) trace file. Incr flushes it into its
    /// own log after the run. None when there is no Observe trace file.
    pub(crate) fn observe_debug_file(&self) -> Option<PathBuf> {
        match &self.kind {
            RuntimeType::TraceFile(file) | RuntimeType::Observe(file) => {
                Some(file.with_extension("debug.log"))
            }
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum RuntimeType {
    Sandbox(PathBuf),
    TraceFile(PathBuf),
    Observe(PathBuf),
    Nothing,
}

#[derive(Debug)]
pub(crate) struct ChildContext {
    pub(crate) child: ManagedChild,
    pub(crate) stdout_thread: JoinHandle<Result<ChildResult>>,
    pub(crate) stderr_thread: JoinHandle<Result<ChildResult>>,
}

#[derive(Debug)]
pub(crate) struct ManagedChild(Child);

impl std::ops::Deref for ManagedChild {
    type Target = Child;
    fn deref(&self) -> &Child {
        &self.0
    }
}

impl std::ops::DerefMut for ManagedChild {
    fn deref_mut(&mut self) -> &mut Child {
        &mut self.0
    }
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        if matches!(self.0.try_wait(), Ok(Some(_))) {
            return;
        }
        let _ = kill_child(&self.0);
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(250);
        while matches!(self.0.try_wait(), Ok(None)) && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ChildResult {
    Completed { length: usize, broken_pipe: bool },
    BrokenPipe,
}

/// Preserve the caller's argument boundaries and fingerprint execution inputs.
pub(crate) fn create(arguments: Vec<String>, environment: &HashMap<String, String>) -> Result<Command> {
    let mut arguments = arguments.into_iter();
    let name = arguments.next().ok_or_else(|| anyhow!("Empty command"))?;
    let arguments: Vec<_> = arguments.collect();

    let excluded_variables = EXCLUDED_VARIABLES.iter().copied().collect::<HashSet<_>>();
    let environment = environment
        .iter()
        .filter_map(|(variable, value)| {
            if !excluded_variables.contains(variable.as_str())
                && !is_mktemp_path(value)
                && (!variable.starts_with("BASH_FUNC_") || !variable.ends_with("%%"))
            {
                Some((variable.clone(), value.clone()))
            } else {
                None
            }
        })
        .collect::<BTreeMap<_, _>>();

    let working_directory = std::env::current_dir()?;

    let executable = executable_state(&name, &environment);
    let standard_tool = executable.as_ref().is_some_and(|state| {
        ["/usr/bin", "/bin"].iter().any(|directory| {
            fs::canonicalize(Path::new(directory).join(&name))
                .is_ok_and(|path| path.as_os_str().as_bytes() == state.path_bytes)
        })
    });
    let key_data = ops::data::encode_to_bytes(&CommandKey {
        name: &name,
        arguments: &arguments,
        environment: &environment,
        working_directory: working_directory.as_os_str().as_bytes(),
        executable,
    })?;
    let hash = ops::data::hash_bytes(&key_data);

    Ok(Command {
        name,
        arguments,
        environment,
        hash,
        inherited_descriptors: inherited_descriptors()?,
        standard_tool,
    })
}

// Resolve the executable using execvp's search order. Static annotations only
// describe the installed system tools, not arbitrary programs with their names.
fn executable_state(name: &str, environment: &BTreeMap<String, String>) -> Option<ExecutableState> {
    let candidates = if name.contains('/') {
        vec![PathBuf::from(name)]
    } else {
        std::env::split_paths(environment.get("PATH").map_or("/bin:/usr/bin", String::as_str))
            .map(|directory| directory.join(name))
            .collect()
    };
    for candidate in candidates {
        let Ok(c_path) = std::ffi::CString::new(candidate.as_os_str().as_bytes()) else {
            continue;
        };
        if unsafe { libc::access(c_path.as_ptr(), libc::X_OK) } != 0 {
            continue;
        }
        let Ok(path) = fs::canonicalize(candidate) else {
            continue;
        };
        let Ok(metadata) = fs::metadata(&path) else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        if ops::hash_cache::enabled() {
            let Some(content_hash) = fs::File::open(&path)
                .ok()
                .and_then(|file| ops::hash_cache::hash_open_file(&path, file, &metadata).ok())
            else {
                continue;
            };
            return Some(ExecutableState {
                path_bytes: path.as_os_str().as_bytes().to_vec(),
                content_hash: Some(content_hash),
                inode: 0,
                changed_sec: 0,
                changed_nsec: 0,
                modified_sec: 0,
                modified_nsec: 0,
                size: metadata.len(),
                mode: metadata.mode(),
            });
        }
        return Some(ExecutableState {
            path_bytes: path.as_os_str().as_bytes().to_vec(),
            content_hash: None,
            inode: metadata.ino(),
            changed_sec: metadata.ctime(),
            changed_nsec: metadata.ctime_nsec(),
            modified_sec: metadata.mtime(),
            modified_nsec: metadata.mtime_nsec(),
            size: metadata.len(),
            mode: metadata.mode(),
        });
    }
    None
}

// A default `mktemp` path is random per run, so keying on it never hits.
fn is_mktemp_path(value: &str) -> bool {
    let Some(name) = value.strip_prefix("/tmp/tmp.") else {
        return false;
    };
    name.len() == 10 && name.bytes().all(|b| b.is_ascii_alphanumeric())
}

// Cargo's jobserver pipe only hands out tokens; it never changes outputs.
fn jobserver_descriptors() -> Vec<i32> {
    let Ok(flags) = std::env::var("CARGO_MAKEFLAGS") else {
        return Vec::new();
    };
    flags
        .split_whitespace()
        .filter_map(|flag| {
            flag.strip_prefix("--jobserver-auth=")
                .or_else(|| flag.strip_prefix("--jobserver-fds="))
        })
        .flat_map(|fds| fds.split(',').filter_map(|fd| fd.parse::<i32>().ok()).collect::<Vec<_>>())
        .collect()
}

/// Inherited fds can carry state outside the cache key; Rust's own close-on-exec handles are not inherited.
fn inherited_descriptors() -> Result<Vec<i32>> {
    let jobserver = jobserver_descriptors();
    let mut fds = Vec::new();
    for entry in fs::read_dir("/proc/self/fd")? {
        let entry = entry?;
        let Some(fd) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<i32>().ok())
        else {
            continue;
        };
        if fd <= 2 || jobserver.contains(&fd) {
            continue;
        }
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if flags >= 0 && flags & libc::FD_CLOEXEC == 0 {
            fds.push(fd);
        }
    }
    fds.sort_unstable();
    Ok(fds)
}

/// Inherited fds the observer must watch: any use of one keeps the record from being saved.
static WATCHED_FDS: std::sync::OnceLock<Vec<i32>> = std::sync::OnceLock::new();

pub(crate) fn watch_inherited_descriptors(fds: Vec<i32>) {
    let _ = WATCHED_FDS.set(fds);
}

pub(crate) fn watched_descriptors() -> &'static [i32] {
    WATCHED_FDS.get().map_or(&[], Vec::as_slice)
}

/// Whether the eBPF observer can watch `fds` for use (it covers fds 3..=63).
pub(crate) fn can_watch_descriptors(config: &Config, fds: &[i32]) -> bool {
    config.observe_ebpf
        && config.observe_command.is_some()
        && std::env::var_os("OBSERVE_DAEMON_SOCKET").is_some()
        && fds.iter().all(|fd| (3..64).contains(fd))
}

pub(crate) fn spawn(config: &Config, command: &Command, runtime: &Runtime) -> Result<ChildContext> {
    spawn_with_signal(config, command, runtime, &AlwaysReady)
}

pub(crate) fn spawn_with_signal<R>(
    config: &Config,
    command: &Command,
    runtime: &Runtime,
    destination_ready: &R,
) -> Result<ChildContext>
where
    R: Clone + ReadySignal + Send + 'static,
{
    if let RuntimeType::Sandbox(directory) = &runtime.kind {
        fs::create_dir_all(directory)?;
    } else if let RuntimeType::TraceFile(file) | RuntimeType::Observe(file) = &runtime.kind
        && let Some(parent) = file.parent()
    {
        fs::create_dir_all(parent)?;
    }

    let stdout_capture = create_capture_file(&runtime.stdout_file)?;
    let stderr_capture = create_capture_file(&runtime.stderr_file)?;
    let mut child = ManagedChild(spawn_child(config, command, runtime)?);
    let mut child_stdout = child.stdout.take().unwrap();
    let mut child_stderr = child.stderr.take().unwrap();
    let config = config.clone();
    let destination_ready = destination_ready.clone();

    let stdout_thread = thread::spawn({
        let config = config.clone();
        let destination_ready = destination_ready.clone();
        move || {
            capture_stream(
                &config,
                &mut child_stdout,
                &mut io::stdout(),
                stdout_capture,
                &destination_ready,
            )
        }
    });
    let stderr_thread = thread::spawn({
        move || {
            capture_stream(
                &config,
                &mut child_stderr,
                &mut io::stderr(),
                stderr_capture,
                &destination_ready,
            )
        }
    });

    Ok(ChildContext {
        child,
        stdout_thread,
        stderr_thread,
    })
}

fn spawn_child(config: &Config, command: &Command, runtime: &Runtime) -> Result<Child> {
    let use_observe = config.observe_command.is_some();
    let observed = use_observe
        && matches!(
            runtime.kind,
            RuntimeType::Observe(_) | RuntimeType::TraceFile(_)
        );
    let daemon_socket = std::env::var_os("OBSERVE_DAEMON_SOCKET").filter(|_| observed);

    // eBPF backend (default): run under `ebpf-observe --ptrace-prestate`, which
    // registers with the daemon and snapshots pre-states at file-changing syscalls.
    let prestate_tracer = daemon_socket
        .as_ref()
        .filter(|_| std::env::var_os("INCR_EBPF_PRESTATE").is_none_or(|value| value != "0"))
        .and_then(|_| std::env::var("OBSERVE_EBPF_BIN").ok());

    // INCR_EBPF_PRESTATE=0: register this process and run the command directly;
    // pre-write states are reported unknown.
    if prestate_tracer.is_none()
        && let Some(socket) = &daemon_socket
    {
        return spawn_child_daemon(config, command, runtime, std::path::Path::new(socket));
    }

    let shell_command = match &runtime.kind {
        RuntimeType::Sandbox(_) => &config.try_command,
        RuntimeType::TraceFile(_) => {
            if use_observe {
                config.observe_command.as_ref().unwrap()
            } else {
                STRACE_COMMAND
            }
        }
        RuntimeType::Observe(_) => config.observe_command.as_ref().unwrap(),
        RuntimeType::Nothing => &command.name,
    };
    let mut child = match &prestate_tracer {
        Some(tracer) => ShellCommand::new(tracer),
        None => ShellCommand::new(shell_command),
    };
    if let Some(gate) = &runtime.effect_gate {
        child.arg("--effect-gate").arg(&gate.path);
    }
    if let Some(directory) = &runtime.snapshot_directory {
        child.arg("--snapshot-dir").arg(directory);
        child
            .arg("--snapshot-exclude")
            .arg(directory.join("exclude.json"));
    }

    match &runtime.kind {
        RuntimeType::Sandbox(directory) => {
            child.env("TRY_IGNORE_FILE", directory.join(".ignore.pending"));
            child.arg("-D");
            child.arg(ops::file::path_to_string(directory)?);
            child.arg(STRACE_COMMAND);
            child.args(["-yf", "-s", "4096"]);
            child.arg("--seccomp-bpf");
            child.arg("--trace=fork,vfork,clone,clone3,%file");
            child.arg("-o");
            child.arg(format!("/tmp/{TRACE_FILE}"));
            child.arg(&command.name);
            child.args(&command.arguments);
        }
        RuntimeType::TraceFile(file) | RuntimeType::Observe(file) if use_observe => {
            if ops::cache_debug_enabled()
                && let Some(path) = runtime.observe_debug_file()
            {
                child.env("OBSERVE_DEBUG_LOG", path);
            }
            if let Some(executable) = &config.observe_detach_executable {
                child.arg("--detach-executable").arg(executable);
            }
            child.args(["--json", "--hash", "--dependencies"]);
            if config.observe_ebpf {
                child.arg("--ebpf");
                for fd in watched_descriptors() {
                    child.arg("--inherited-fd").arg(fd.to_string());
                }
                for path in crate::config::docker_cache_paths() {
                    child.arg("--ignore-cache-dependency").arg(path);
                }
            }
            if prestate_tracer.is_some() {
                child.arg("--ptrace-prestate");
            }
            if ops::hash_cache::enabled() {
                child.arg("--hash-dependencies");
            }
            child.arg("--output").arg(file);
            child.args(["--no-filter", "--"]);
            child.arg(&command.name).args(&command.arguments);
        }
        RuntimeType::TraceFile(file) => {
            child.args([
                "-yf",
                "-s",
                "4096",
                "--seccomp-bpf",
                "--trace=fork,vfork,clone,clone3,%file",
                "-o",
            ]);
            child.arg(file);
            child.arg(&command.name).args(&command.arguments);
        }
        RuntimeType::Observe(_) => anyhow::bail!("Observe runtime requires an Observe executable"),
        RuntimeType::Nothing => {
            child.args(&command.arguments);
        }
    };

    child
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    unsafe {
        child.pre_exec(|| {
            // A dead owner must not leave a gate-blocked tracer behind.
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == -1 {
                return Err(IoError::last_os_error());
            }
            if libc::setpgid(0, 0) == -1 {
                Err(IoError::last_os_error())
            } else {
                Ok(())
            }
        });
    }

    Ok(child.spawn()?)
}

/// eBPF daemon backend: spawn the bare command and register this process so the
/// command inherits the daemon scope. No `observe` wrapper, no extra process.
fn spawn_child_daemon(
    config: &Config,
    command: &Command,
    runtime: &Runtime,
    socket: &Path,
) -> Result<Child> {
    let mut child = ShellCommand::new(&command.name);
    child.args(&command.arguments);
    child
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    unsafe {
        child.pre_exec(|| {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) == -1 {
                return Err(IoError::last_os_error());
            }
            if libc::setpgid(0, 0) == -1 {
                Err(IoError::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    // Register right before spawning, so the only thing we fork while scoped is
    // the command itself. incr's own events are dropped by the daemon.
    let detach = config
        .observe_detach_executable
        .as_deref()
        .map(Path::new);
    let session = observe_core::register(socket, detach, watched_descriptors())?;
    *runtime.daemon_session.borrow_mut() = Some(session);
    Ok(child.spawn()?)
}

fn create_capture_file(path: &Path) -> Result<File> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    Ok(File::create(path)?)
}

fn capture_stream<S, D, R>(
    config: &Config,
    source: &mut S,
    destination: &mut D,
    capture_file: File,
    destination_ready: &R,
) -> Result<ChildResult>
where
    S: Read,
    D: Write,
    R: ReadySignal,
{
    let mut file_writer = BufWriter::with_capacity(BUFFER_SIZE, capture_file);

    if !config.compress_output {
        let output = capture_into_stream(config, source, destination, &mut file_writer, destination_ready);
        file_writer.flush()?;
        output
    } else {
        let mut compressor = Encoder::new(file_writer, COMPRESSION_LEVEL)?;
        let output = capture_into_stream(config, source, destination, &mut compressor, destination_ready);
        compressor.finish()?.flush()?;
        output
    }
}

fn capture_into_stream<S, D, W, R>(
    config: &Config,
    source: &mut S,
    destination: &mut D,
    stream: &mut W,
    destination_ready: &R,
) -> Result<ChildResult>
where
    S: Read,
    D: Write,
    W: Write,
    R: ReadySignal,
{
    let mut chunk = [0; BUFFER_SIZE];
    let mut pending = None;
    let mut destination_broken = false;
    let mut length = 0;

    loop {
        let count = match source.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        };
        stream.write_all(&chunk[..count])?;
        if !destination_ready.check_ready() {
            let pending = pending.get_or_insert_with(|| PendingOutput::new(&config.cache_directory));
            pending.sender.send(&chunk[..count])?;
            pending.length += count;
            continue;
        }
        if let Some(pending) = pending.take() {
            length += pending.length;
            destination_broken = pending.forward(destination)?;
        }
        if !destination_broken && let Err(error) = destination.write_all(&chunk[..count]) {
            if error.kind() != ErrorKind::BrokenPipe {
                return Err(error.into());
            }
            destination_broken = true;
        }
        length += count;
        if destination_broken && config.short_circuit {
            return Ok(ChildResult::BrokenPipe);
        }
    }
    if let Some(pending) = pending {
        destination_ready.wait_until_ready();
        length += pending.length;
        destination_broken = pending.forward(destination)?;
        if destination_broken && config.short_circuit {
            return Ok(ChildResult::BrokenPipe);
        }
    }

    Ok(ChildResult::Completed {
        length,
        broken_pipe: destination_broken,
    })
}

struct PendingOutput {
    sender: ops::spool::Sender,
    receiver: ops::spool::Receiver,
    length: usize,
}

impl PendingOutput {
    fn new(directory: &Path) -> Self {
        let (sender, receiver) = ops::spool::create(directory);
        Self {
            sender,
            receiver,
            length: 0,
        }
    }

    fn forward(self, destination: &mut impl Write) -> Result<bool> {
        drop(self.sender);
        Ok(self.receiver.forward(destination)? == crate::ops::stream::TransferOutcome::BrokenPipe)
    }
}

pub(crate) fn restore_snapshot(observe: &str, directory: &Path) -> Result<()> {
    let mut child = ManagedChild(
        ShellCommand::new(observe)
            .arg("revert")
            .arg(directory)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .process_group(0)
            .spawn()?,
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        if let Some(status) = child.try_wait()? {
            anyhow::ensure!(
                status.success(),
                "cannot restore speculative filesystem effects: {status}"
            );
            return Ok(());
        }
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "snapshot restoration exceeded its deadline"
        );
        thread::sleep(std::time::Duration::from_millis(1));
    }
}

pub(crate) fn exit_code(status: std::process::ExitStatus) -> i32 {
    status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0))
}

pub(crate) fn kill_child(child: &Child) -> Result<()> {
    let group_id = child.id() as i32;
    let kill_result = unsafe { libc::kill(-group_id, libc::SIGKILL) };
    if kill_result == -1 && IoError::last_os_error().raw_os_error() != Some(libc::ESRCH) {
        Err(IoError::last_os_error().into())
    } else {
        Ok(())
    }
}

/// All execution threads have finished. Reap adopted descendants left by a
/// cancelled tracer instead of leaving zombies to the host's init process.
pub(crate) fn reap_children() {
    let children_path = format!("/proc/self/task/{}/children", std::process::id());
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
    loop {
        let mut status = 0;
        while unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) } > 0 {}
        let children = fs::read_to_string(&children_path).unwrap_or_default();
        if children.trim().is_empty() {
            break;
        }
        for pid in children
            .split_whitespace()
            .filter_map(|pid| pid.parse::<i32>().ok())
        {
            unsafe {
                libc::kill(pid, libc::SIGKILL);
            }
        }
        if std::time::Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

/// Stop Observe, allowing its termination handler to stop/reap all tracees and
/// persist the partial dependency report before any cached effects are installed.
pub(crate) fn stop_observed_child(child: &mut Child) -> Result<()> {
    if child.try_wait()?.is_none() {
        if unsafe { libc::kill(child.id() as i32, libc::SIGTERM) } != 0 {
            return Err(IoError::last_os_error().into());
        }
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        while child.try_wait()?.is_none() {
            if std::time::Instant::now() >= deadline {
                kill_child(child)?;
                child.wait()?;
                reap_children();
                anyhow::bail!("Observe did not stop within the replay deadline");
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }
    reap_children();
    let children = fs::read_to_string(format!("/proc/self/task/{}/children", std::process::id()))?;
    if !children.trim().is_empty() {
        anyhow::bail!("refusing replay while child processes remain");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mktemp_paths_and_cargo_makeflags_do_not_change_command_identity() -> Result<()> {
        let base = HashMap::from([("PATH".to_owned(), "/bin:/usr/bin".to_owned())]);
        let mut first = base.clone();
        first.insert("TMPFILE".to_owned(), "/tmp/tmp.Ab3dEf9hIj".to_owned());
        first.insert("CARGO_MAKEFLAGS".to_owned(), "-j --jobserver-fds=3,4".to_owned());
        let mut second = base.clone();
        second.insert("TMPFILE".to_owned(), "/tmp/tmp.Zz0yXw1vUt".to_owned());
        second.insert("CARGO_MAKEFLAGS".to_owned(), "-j --jobserver-auth=5,6".to_owned());
        let argv = vec!["echo".to_owned(), "value".to_owned()];
        assert_eq!(create(argv.clone(), &first)?.hash, create(argv.clone(), &second)?.hash);
        assert!(!is_mktemp_path("/tmp/tmp.short"));
        assert!(!is_mktemp_path("/tmp/mydir/tmp.Ab3dEf9hIj"));
        Ok(())
    }

    #[test]
    fn debug_cache_flag_does_not_change_command_identity() -> Result<()> {
        let base = HashMap::from([("PATH".to_owned(), "/bin:/usr/bin".to_owned())]);
        let mut debug = base.clone();
        debug.insert("INCR_DEBUG_CACHE".to_owned(), "1".to_owned());

        let command = create(vec!["echo".to_owned(), "value".to_owned()], &base)?;
        let debug_command = create(vec!["echo".to_owned(), "value".to_owned()], &debug)?;

        assert_eq!(command.hash, debug_command.hash);
        assert!(!debug_command.environment.contains_key("INCR_DEBUG_CACHE"));
        Ok(())
    }

    #[test]
    fn try_wrapper_environment_does_not_change_command_identity() -> Result<()> {
        let mut first = HashMap::from([
            ("PATH".to_owned(), "/bin:/usr/bin".to_owned()),
            ("EXECID".to_owned(), "first-run".to_owned()),
            ("LOWER_DIRS".to_owned(), "/tmp/first/lower".to_owned()),
            ("SANDBOX_DIR".to_owned(), "/tmp/try-first".to_owned()),
            (
                "UPDATED_DIRS_AND_MOUNTS".to_owned(),
                "/tmp/first/mounts".to_owned(),
            ),
            ("try_mount_log".to_owned(), "/tmp/first/mount.log".to_owned()),
        ]);
        let mut second = first.clone();
        second.insert("EXECID".to_owned(), "second-run".to_owned());
        second.insert("LOWER_DIRS".to_owned(), "/tmp/second/lower".to_owned());
        second.insert("SANDBOX_DIR".to_owned(), "/tmp/try-second".to_owned());
        second.insert(
            "UPDATED_DIRS_AND_MOUNTS".to_owned(),
            "/tmp/second/mounts".to_owned(),
        );
        second.insert("try_mount_log".to_owned(), "/tmp/second/mount.log".to_owned());

        let first_command = create(vec!["sha256sum".to_owned(), "stable.txt".to_owned()], &first)?;
        let second_command = create(vec!["sha256sum".to_owned(), "stable.txt".to_owned()], &second)?;

        assert_eq!(first_command.hash, second_command.hash);
        for variable in [
            "EXECID",
            "LOWER_DIRS",
            "SANDBOX_DIR",
            "UPDATED_DIRS_AND_MOUNTS",
            "try_mount_log",
        ] {
            assert!(!first_command.environment.contains_key(variable));
            assert!(!second_command.environment.contains_key(variable));
        }

        first.insert("MODE".to_owned(), "first".to_owned());
        second.insert("MODE".to_owned(), "second".to_owned());
        assert_ne!(
            create(vec!["sha256sum".to_owned(), "stable.txt".to_owned()], &first)?.hash,
            create(vec!["sha256sum".to_owned(), "stable.txt".to_owned()], &second)?.hash,
        );
        Ok(())
    }

    #[test]
    fn dropping_running_child_stops_and_reaps_it() -> Result<()> {
        let child = ShellCommand::new("sleep").arg("30").process_group(0).spawn()?;
        let process_id = child.id() as i32;
        drop(ManagedChild(child));
        let mut status = 0;
        assert_eq!(
            unsafe { libc::waitpid(process_id, &mut status, libc::WNOHANG) },
            -1
        );
        assert_eq!(IoError::last_os_error().raw_os_error(), Some(libc::ECHILD));
        Ok(())
    }
}
