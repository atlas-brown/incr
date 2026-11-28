use anyhow::Result;
use rand::Rng;
use std::fs;
use std::io::{self, ErrorKind, IsTerminal, Read};
use std::os::fd::AsRawFd;
use std::process::{Child, ChildStdin};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::thread::{self, JoinHandle};
use xxhash_rust::xxh3::Xxh3;

use crate::cache::CacheData;
use crate::cache::batch_cache::{self, CacheCursor};
use crate::command::{self, ChildContext, Command, Runtime, RuntimeType};
use crate::config::{BUFFER_SIZE, Config, TraceType};
use crate::execution;
use crate::execution::dependency;
use crate::execution::run;
use crate::ops::stream::TransferOutcome;
use crate::ops::{self, BROKEN_PIPE_CODE, ExitCode, debug_log};

#[derive(Debug)]
struct StdinContext {
    hash: u64,
    broken_pipe: bool,
    thread: Option<JoinHandle<Result<TransferOutcome>>>,
}

#[derive(Clone, Debug)]
enum CacheStatus {
    Valid(CacheData),
    Invalid(ExitCode),
}

pub(crate) fn execute(config: &Config, command: &Command) -> Result<ExitCode> {
    debug_log!(
        "[incr] command cache: observing {} {:?} (observe={}, effect_policy={:?}, assume_text={}, full_tracing={})",
        command.name,
        command.arguments,
        config.observe_command.is_some(),
        config.effect_policy,
        config.assume_text,
        config.full_tracing,
    );
    let t_validate = std::time::Instant::now();
    let mut candidates = if config.disable_cache {
        Vec::new()
    } else {
        crate::cache::candidates::validate(config, command)?
    };
    debug_log!(
        "[incr] timing: validate {:.3}s ({} candidates)",
        t_validate.elapsed().as_secs_f64(),
        candidates.len()
    );
    let empty_hash = ops::data::hash_bytes(&[]);
    if !config.disable_cache
        && stdin_is_known_empty()
        && let Some(candidate) = match candidates
            .iter()
            .position(|candidate| candidate.stdin_hash == empty_hash)
        {
            Some(index) => Some(candidates.remove(index)),
            None => crate::cache::candidates::lookup(config, command, empty_hash)?,
        }
    {
        debug_log!(
            "[incr] command cache: {} {:?} replayed without starting command (empty stdin)",
            command.name, command.arguments
        );
        execution::record::write_outer_dependencies(&candidate.data, Some(&command.name), true)?;
        return run::replay(
            config,
            &candidate.cache,
            &candidate.data,
            &run::OutputMetadata::default(),
        );
    }
    // Prefetch and validate stdin when speculation is off.
    let mut stdin_prefix = Vec::new();
    if !config.disable_cache
        && !speculation_allowed()
        && (!candidates.is_empty() || crate::cache::candidates::has_records(config, command))
    {
        let prefetched = prefetch_stdin()?;
        if prefetched.complete {
            let hash = ops::data::hash_bytes(&prefetched.data);
            if let Some(candidate) = match candidates.iter().position(|c| c.stdin_hash == hash) {
                Some(index) => Some(candidates.remove(index)),
                None => crate::cache::candidates::lookup(config, command, hash)?,
            } {
                debug_log!(
                    "[incr] command cache: {} {:?} replayed without starting command (stdin read first)",
                    command.name, command.arguments
                );
                execution::record::write_outer_dependencies(&candidate.data, Some(&command.name), true)?;
                return run::replay(
                    config,
                    &candidate.cache,
                    &candidate.data,
                    &run::OutputMetadata::default(),
                );
            }
        }
        stdin_prefix = prefetched.data;
    }
    let stdout_before = run::stdout_file_stat();
    let mut runtime = create_child_runtime(config)?;
    if config.observe_command.is_some() && !matches!(runtime.kind, RuntimeType::Nothing) {
        runtime.effect_gate = Some(Arc::new(crate::effect_gate::EffectGate::create(
            runtime.stdout_file.with_extension("gate"),
        )?));
    }
    // Speculation needs snapshots, which the eBPF backend lacks.
    if !candidates.is_empty() && runtime.effect_gate.is_some() && speculation_allowed() {
        runtime.snapshot_directory = Some(runtime.stdout_file.with_extension("snapshot"));
    }
    let _cleanup = run::TemporaryRuntime(&runtime);
    if let Some(directory) = &runtime.snapshot_directory {
        let mut excluded = candidates[0].data.write_outputs.clone();
        for candidate in &candidates[1..] {
            excluded.retain(|path| candidate.data.write_outputs.contains(path));
        }
        fs::create_dir_all(directory)?;
        fs::write(directory.join("exclude.json"), serde_json::to_vec(&excluded)?)?;
    }

    let ChildContext {
        mut child,
        stdout_thread,
        stderr_thread,
    } = command::spawn(config, command, &runtime)?;

    let child_stdin = child.stdin.take().unwrap();
    let stdin_context =
        capture_stdin(child_stdin, &mut child, &config.cache_directory, &stdin_prefix)?;
    let selected = candidates
        .into_iter()
        .find(|candidate| candidate.stdin_hash == stdin_context.hash);
    let (cache, prevalidated) = match selected {
        Some(candidate) => (candidate.cache, Some(candidate.data)),
        None => (CacheCursor::from_hash(config, command, stdin_context.hash)?, None),
    };
    cache.create_directory()?;

    if stdin_context.broken_pipe {
        let exit_code = command::exit_code(child.wait()?);
        run::join_stream_threads(stdin_context.thread, stdout_thread, stderr_thread)?;
        run::clean_child_runtime(&runtime)?;
        cache.clean()?;
        return Ok(ExitCode(exit_code));
    }

    let cache_status = if config.disable_cache {
        CacheStatus::Invalid(ExitCode(command::exit_code(child.wait()?)))
    } else {
        load_cache_data(config, &cache, child, &runtime, prevalidated)?
    };
    // Fold the inner Observe run's diagnostics into this command's incr log,
    // between the opening "observing" line and the verdict below.
    if let Some(observe_debug) = runtime.observe_debug_file() {
        crate::ops::flush_observe_debug(&observe_debug);
    }
    {
        let result = if config.disable_cache {
            "executed (cache disabled)"
        } else if matches!(&cache_status, CacheStatus::Valid(_)) {
            "replayed"
        } else {
            "executed"
        };
        debug_log!(
            "[incr] command cache: {} {:?} {result}",
            command.name, command.arguments
        );
    }
    let outputs = match run::join_stream_threads(stdin_context.thread, stdout_thread, stderr_thread)? {
        Some(outputs) => outputs,
        None => {
            run::clean_child_runtime(&runtime)?;
            return Ok(BROKEN_PIPE_CODE);
        }
    };

    match cache_status {
        CacheStatus::Valid(cached_data) => {
            execution::record::write_outer_dependencies(&cached_data, Some(&command.name), true)?;
            debug_log!(
                "Cache valid: {} {:?} {}",
                command.name,
                command.arguments,
                stdin_context.hash,
            );
            run::clean_child_runtime(&runtime)?;
            let status = run::replay(config, &cache, &cached_data, &outputs)?;
            Ok(status)
        }
        CacheStatus::Invalid(exit_code) => {
            debug_log!(
                "Cache invalid: {} {:?} {}",
                command.name,
                command.arguments,
                stdin_context.hash,
            );
            let stdout_file = run::stdout_file_state(stdout_before, outputs.stdout_length);
            let (status, cached_data) =
                save_command_data(config, command, cache, &runtime, exit_code, stdout_file)?;
            execution::record::write_outer_dependencies(&cached_data, Some(&command.name), false)?;
            Ok(if outputs.broken_pipe {
                BROKEN_PIPE_CODE
            } else {
                status
            })
        }
    }
}

/// Off under incr-docker.
fn speculation_allowed() -> bool {
    std::env::var_os("INCR_DOCKER_DEPENDENCY_REPORT").is_none()
}

fn stdin_is_known_empty() -> bool {
    let stdin = io::stdin();
    stdin_is_known_empty_fd(stdin.as_raw_fd(), stdin.is_terminal())
}

fn stdin_is_known_empty_fd(fd: std::os::fd::RawFd, is_terminal: bool) -> bool {
    if is_terminal
        || fs::read_link(format!("/proc/self/fd/{fd}"))
            .is_ok_and(|target| target == std::path::Path::new("/dev/null"))
    {
        return true;
    }

    let mut metadata = std::mem::MaybeUninit::<libc::stat>::uninit();
    if unsafe { libc::fstat(fd, metadata.as_mut_ptr()) } == 0 {
        let metadata = unsafe { metadata.assume_init() };
        if metadata.st_mode & libc::S_IFMT == libc::S_IFREG {
            let offset = unsafe { libc::lseek(fd, 0, libc::SEEK_CUR) };
            return offset >= 0 && offset as u64 == metadata.st_size as u64;
        }
    }

    let mut descriptor = libc::pollfd {
        fd,
        events: libc::POLLIN | libc::POLLHUP,
        revents: 0,
    };
    if unsafe { libc::poll(&mut descriptor, 1, 0) } != 1 || descriptor.revents & libc::POLLHUP == 0 {
        return false;
    }

    let mut available = 0;
    (unsafe { libc::ioctl(fd, libc::FIONREAD, &mut available) } == 0) && available == 0
}

fn create_child_runtime(config: &Config) -> Result<Runtime> {
    let key = rand::rng().random_range(0..u64::MAX);
    let stdout_file = config.cache_directory.join(format!("stdout_{key}.incr"));
    let stderr_file = config.cache_directory.join(format!("stderr_{key}.incr"));

    if config.trace_type == TraceType::Nothing {
        return Ok(Runtime {
            kind: RuntimeType::Nothing,
            stdout_file,
            stderr_file,
            effect_gate: None,
            snapshot_directory: None,
            daemon_session: std::cell::RefCell::new(None),
        });
    }
    if config.trace_type == TraceType::TraceFile {
        let trace_file = if config.observe_command.is_some() {
            config.cache_directory.join(format!("observe_{key}.json"))
        } else {
            config.cache_directory.join(format!("trace_{key}.txt"))
        };
        return Ok(Runtime {
            kind: RuntimeType::TraceFile(trace_file),
            stdout_file,
            stderr_file,
            effect_gate: None,
            snapshot_directory: None,
            daemon_session: std::cell::RefCell::new(None),
        });
    }
    if config.trace_type == TraceType::Observe {
        let trace_file = config.cache_directory.join(format!("observe_{key}.json"));
        return Ok(Runtime {
            kind: RuntimeType::Observe(trace_file),
            stdout_file,
            stderr_file,
            effect_gate: None,
            snapshot_directory: None,
            daemon_session: std::cell::RefCell::new(None),
        });
    }

    let sandbox_directory = config.cache_directory.join(format!("sandbox_{key}"));
    if sandbox_directory.is_dir() {
        batch_cache::remove_sandbox(&sandbox_directory)?;
    } else if sandbox_directory.is_file() {
        fs::remove_file(&sandbox_directory)?;
    }
    fs::create_dir_all(&sandbox_directory)?;

    Ok(Runtime {
        kind: RuntimeType::Sandbox(sandbox_directory),
        stdout_file,
        stderr_file,
        effect_gate: None,
        snapshot_directory: None,
            daemon_session: std::cell::RefCell::new(None),
    })
}

/// `complete`: EOF reached.
struct PrefetchedStdin {
    data: Vec<u8>,
    complete: bool,
}

/// Past either bound, fall back to streaming.
const PREFETCH_LIMIT_BYTES: usize = 64 << 20;
const PREFETCH_IDLE_MS: i32 = 10_000;

fn prefetch_stdin() -> Result<PrefetchedStdin> {
    let mut process_stdin = io::stdin().lock();
    let mut data = Vec::new();
    if process_stdin.is_terminal() {
        return Ok(PrefetchedStdin { data, complete: false });
    }
    let mut chunk = [0; BUFFER_SIZE];
    loop {
        if data.len() >= PREFETCH_LIMIT_BYTES {
            return Ok(PrefetchedStdin { data, complete: false });
        }
        let mut pollfd = libc::pollfd {
            fd: process_stdin.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut pollfd, 1, PREFETCH_IDLE_MS) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(error.into());
        }
        if ready == 0 {
            // Idle producer.
            return Ok(PrefetchedStdin { data, complete: false });
        }
        match process_stdin.read(&mut chunk) {
            Ok(0) => return Ok(PrefetchedStdin { data, complete: true }),
            Ok(count) => data.extend_from_slice(&chunk[..count]),
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        }
    }
}

fn capture_stdin(
    child_stdin: ChildStdin,
    child: &mut Child,
    directory: &std::path::Path,
    prefix: &[u8],
) -> Result<StdinContext> {
    let mut process_stdin = io::stdin().lock();
    if process_stdin.is_terminal() && prefix.is_empty() {
        return Ok(StdinContext {
            hash: ops::data::hash_bytes(&[]),
            broken_pipe: false,
            thread: None,
        });
    }

    let (sender, receiver) = ops::spool::create(directory);
    let stdin_broken = Arc::new(AtomicBool::new(false));
    let stdin_thread = thread::spawn({
        let stdin_broken = Arc::clone(&stdin_broken);
        move || {
            let result = receiver.forward(child_stdin)?;
            if result == TransferOutcome::BrokenPipe {
                stdin_broken.store(true, Ordering::Release);
            }
            Ok(result)
        }
    });
    let mut chunk = [0; BUFFER_SIZE];
    let mut hasher = Xxh3::new();
    if !prefix.is_empty() {
        if !sender.send(prefix)? {
            stdin_broken.store(true, Ordering::Release);
        }
        hasher.update(prefix);
    }

    loop {
        if stdin_broken.load(Ordering::Acquire) {
            break;
        }
        // The producer may keep stdin open after the command has enough data.
        // Poll rather than blocking forever on the next read in that case.
        let mut pollfd = libc::pollfd {
            fd: process_stdin.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let ready = unsafe { libc::poll(&mut pollfd, 1, 20) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(error.into());
        }
        if ready == 0 {
            if child.try_wait()?.is_some() {
                stdin_broken.store(true, Ordering::Release);
                break;
            }
            continue;
        }
        let count = match process_stdin.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        };
        if !sender.send(&chunk[..count])? {
            stdin_broken.store(true, Ordering::Release);
            break;
        }
        hasher.update(&chunk[..count]);
    }
    let broken_pipe = stdin_broken.load(Ordering::Acquire);
    drop(sender);

    Ok(StdinContext {
        hash: hasher.digest(),
        broken_pipe,
        thread: Some(stdin_thread),
    })
}

fn load_cache_data(
    config: &Config,
    cache: &CacheCursor<'_>,
    mut child: command::ManagedChild,
    runtime: &Runtime,
    prevalidated: Option<CacheData>,
) -> Result<CacheStatus> {
    if let Some(data) = prevalidated {
        let before_effects = runtime
            .effect_gate
            .as_ref()
            .is_none_or(|gate| gate.claim_replay());
        if before_effects {
            if child.try_wait()?.is_none() {
                command::kill_child(&child)?;
                child.wait()?;
            }
            command::reap_children();
            return Ok(CacheStatus::Valid(data));
        }
        if runtime.snapshot_directory.is_some()
            && runtime
                .effect_gate
                .as_ref()
                .is_some_and(|gate| gate.has_live_effects())
        {
            super::speculation::stop_and_restore(config, runtime, &mut child, &data)?;
            return Ok(CacheStatus::Valid(data));
        }
        // An unresponsive/unattached tracer remains live; never require a report
        // from a process whose tracing handshake has not completed.
    }
    let t_load = std::time::Instant::now();
    let loaded = cache.load_data()?;
    let t_check = std::time::Instant::now();
    let cached_data = match loaded {
        Some(cached_data) => {
            let valid = dependency::check_cache_valid(cache, &cached_data)?;
            debug_log!(
                "[incr] timing: load {:.3}s check {:.3}s ({} deps, valid={valid})",
                (t_check - t_load).as_secs_f64(),
                t_check.elapsed().as_secs_f64(),
                cached_data.read_dependencies.len()
            );
            if valid
                && runtime
                    .effect_gate
                    .as_ref()
                    .is_none_or(|gate| gate.claim_replay())
            {
                Some(cached_data)
            } else {
                None
            }
        }
        None => {
            debug_log!("[incr] command cache: no saved record");
            None
        }
    };

    match cached_data {
        Some(cached_data) => {
            if child.try_wait()?.is_none() {
                command::kill_child(&child)?;
                child.wait()?;
            }
            run::clean_child_runtime(runtime)?;
            Ok(CacheStatus::Valid(cached_data))
        }
        None => {
            let t_wait = std::time::Instant::now();
            let exit_code = command::exit_code(child.wait()?);
            debug_log!("[incr] timing: child wait {:.3}s", t_wait.elapsed().as_secs_f64());
            cache.clean()?;
            Ok(CacheStatus::Invalid(ExitCode(exit_code)))
        }
    }
}

fn save_command_data(
    config: &Config,
    command: &Command,
    cache: CacheCursor<'_>,
    runtime: &Runtime,
    exit_code: ExitCode,
    stdout_file: Option<crate::cache::StdoutFileState>,
) -> Result<(ExitCode, CacheData)> {
    let t_capture = std::time::Instant::now();
    let mut cache_data = execution::record::capture(config, &cache, runtime, exit_code.0)?;
    cache_data.stdout_file = stdout_file;
    let t_save = std::time::Instant::now();
    if !config.disable_cache {
        cache.save_data(&cache_data)?;
        dependency::save_introspection(config, command, &cache_data)?;
    }
    debug_log!(
        "[incr] timing: capture {:.3}s save {:.3}s ({} deps, {} writes) {} {:?}",
        (t_save - t_capture).as_secs_f64(),
        t_save.elapsed().as_secs_f64(),
        cache_data.read_dependencies.len(),
        cache_data.write_outputs.len(),
        command.name,
        command.arguments
    );

    Ok((exit_code, cache_data))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::fd::{FromRawFd, OwnedFd};

    fn pipe() -> (OwnedFd, OwnedFd) {
        let mut descriptors = [-1; 2];
        assert_eq!(unsafe { libc::pipe(descriptors.as_mut_ptr()) }, 0);
        unsafe {
            (
                OwnedFd::from_raw_fd(descriptors[0]),
                OwnedFd::from_raw_fd(descriptors[1]),
            )
        }
    }

    #[test]
    fn detects_closed_empty_pipe_as_known_empty_stdin() {
        let (reader, writer) = pipe();
        drop(writer);

        assert!(stdin_is_known_empty_fd(reader.as_raw_fd(), false));
    }

    #[test]
    fn does_not_treat_open_or_buffered_pipes_as_empty() {
        let (reader, _writer) = pipe();
        assert!(!stdin_is_known_empty_fd(reader.as_raw_fd(), false));

        let (reader, writer) = pipe();
        assert_eq!(
            unsafe { libc::write(writer.as_raw_fd(), b"x".as_ptr().cast(), 1) },
            1
        );
        drop(writer);
        assert!(!stdin_is_known_empty_fd(reader.as_raw_fd(), false));
    }

    #[test]
    fn detects_dev_null_as_known_empty_stdin() {
        let null = fs::File::open("/dev/null").unwrap();
        assert!(stdin_is_known_empty_fd(null.as_raw_fd(), false));
    }
}
