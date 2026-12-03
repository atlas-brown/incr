use anyhow::Result;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::cache::{CacheData, batch_cache::CacheCursor};
use crate::command::{Runtime, RuntimeType};
use crate::config::Config;
use crate::execution::{self, dependency};
use crate::ops::debug_log;

#[derive(Debug, PartialEq, serde::Serialize)]
struct OuterDependencies {
    complete: bool,
    paths: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    incomplete_reasons: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    command: Option<String>,
    replayed: bool,
}

fn outer_dependencies(cache_data: &CacheData) -> OuterDependencies {
    let mut paths = Vec::with_capacity(cache_data.read_dependencies.len());
    let mut complete = cache_data.dependency_report_complete;
    let mut incomplete_reasons = cache_data.incomplete_reasons.clone();
    let mut non_utf8 = Vec::new();
    for path in cache_data.read_dependencies.keys() {
        if let Some(path) = path.to_str() {
            paths.push(path.to_owned());
        } else {
            non_utf8.push(path);
        }
    }
    if let Some(first) = non_utf8.first() {
        // Not UTF-8: cannot go in the outer report.
        complete = false;
        incomplete_reasons.push(format!(
            "non-UTF-8 read path ({}x, e.g. {:?})",
            non_utf8.len(),
            first
        ));
    }
    if !complete {
        incomplete_reasons.extend(cache_data.replay_barriers.iter().filter_map(|barrier| {
            barrier
                .strip_prefix("dependency report incomplete: ")
                .map(str::to_owned)
        }));
        incomplete_reasons.sort_unstable();
        incomplete_reasons.dedup();
    }
    paths.sort_unstable();
    OuterDependencies {
        complete,
        paths,
        incomplete_reasons,
        command: None,
        replayed: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::DependencyKey;
    use std::collections::{HashMap, HashSet};
    use std::path::PathBuf;

    #[test]
    fn outer_report_completeness_is_independent_of_command_replayability() {
        let cache_data = CacheData {
            exit_code: 0,
            replay_barriers: vec!["asynchronous filesystem operations".to_owned()],
            dependency_report_complete: true,
            incomplete_reasons: Vec::new(),
            read_dependencies: HashMap::from([(
                PathBuf::from("/workspace/input"),
                DependencyKey::Uncacheable,
            )]),
            write_outputs: HashSet::new(),
            compressed_output: false,
            stdout_file: None,
        };

        assert!(!cache_data.is_reusable());
        assert_eq!(
            outer_dependencies(&cache_data),
            OuterDependencies {
                complete: true,
                paths: vec!["/workspace/input".to_owned()],
                incomplete_reasons: Vec::new(),
                command: None,
                replayed: false,
            }
        );
    }

    #[test]
    fn outer_report_is_incomplete_when_trace_coverage_is_incomplete() {
        let cache_data = CacheData {
            exit_code: 0,
            replay_barriers: vec!["dependency report incomplete: unreadable filesystem path".to_owned()],
            dependency_report_complete: false,
            incomplete_reasons: vec!["eBPF events dropped or not flushed".to_owned()],
            read_dependencies: HashMap::from([(
                PathBuf::from("/workspace/input"),
                DependencyKey::DoesNotExist,
            )]),
            write_outputs: HashSet::new(),
            compressed_output: false,
            stdout_file: None,
        };

        assert!(!cache_data.is_reusable());
        let report = outer_dependencies(&cache_data);
        assert!(!report.complete);
        assert_eq!(
            report.incomplete_reasons,
            vec![
                "eBPF events dropped or not flushed".to_owned(),
                "unreadable filesystem path".to_owned()
            ]
        );
    }

    #[test]
    fn writes_outer_dependencies_to_directory() {
        let temp_dir = std::env::temp_dir().join(format!("incr-test-outer-deps-{}", rand::random::<u128>()));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let cache_data = CacheData {
            exit_code: 0,
            replay_barriers: Vec::new(),
            dependency_report_complete: true,
            incomplete_reasons: Vec::new(),
            read_dependencies: HashMap::from([(
                PathBuf::from("/workspace/input"),
                DependencyKey::DoesNotExist,
            )]),
            write_outputs: HashSet::new(),
            compressed_output: false,
            stdout_file: None,
        };

        unsafe {
            std::env::set_var("INCR_DOCKER_DEPENDENCY_REPORT", &temp_dir);
        }
        write_outer_dependencies(&cache_data, Some("test"), false).unwrap();
        write_outer_dependencies(&cache_data, Some("test"), true).unwrap();
        unsafe {
            std::env::remove_var("INCR_DOCKER_DEPENDENCY_REPORT");
        }

        let entries: Vec<_> = std::fs::read_dir(&temp_dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        assert_eq!(entries.len(), 2);
        for entry in entries {
            let content = std::fs::read_to_string(entry).unwrap();
            let parsed: serde_json::Value = serde_json::from_str(&content).unwrap();
            assert_eq!(parsed["complete"], true);
            assert_eq!(parsed["paths"], serde_json::json!(["/workspace/input"]));
        }
        let _ = std::fs::remove_dir_all(&temp_dir);
    }
}

static REPORT_COUNTER: AtomicU64 = AtomicU64::new(0);

pub(crate) fn write_outer_dependencies(
    cache_data: &CacheData,
    command: Option<&str>,
    replayed: bool,
) -> Result<()> {
    let Some(report_path) = std::env::var_os("INCR_DOCKER_DEPENDENCY_REPORT") else {
        return Ok(());
    };
    let path = Path::new(&report_path);
    let mut deps = outer_dependencies(cache_data);
    deps.command = command.map(str::to_owned);
    deps.replayed = replayed;
    let mut record = serde_json::to_vec(&deps)?;

    // If report_path is a directory (or ends with a path separator), write lock-free
    // individual command files in that directory.
    if path.is_dir() || report_path.to_string_lossy().ends_with('/') {
        let counter = REPORT_COUNTER.fetch_add(1, Ordering::Relaxed);
        let filename = format!("{}-{}.json", std::process::id(), counter);
        let dest = path.join(filename);
        std::fs::write(dest, &record)?;
        return Ok(());
    }

    record.push(b'\n');
    let mut report = OpenOptions::new().create(true).append(true).open(path)?;
    let fd = report.as_raw_fd();
    if unsafe { libc::flock(fd, libc::LOCK_EX) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let result = report.write_all(&record);
    let unlock = unsafe { libc::flock(fd, libc::LOCK_UN) };
    result?;
    if unlock != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

pub(crate) fn capture(
    config: &Config,
    cache: &CacheCursor<'_>,
    runtime: &Runtime,
    exit_code: i32,
) -> Result<CacheData> {
    let t_parse = std::time::Instant::now();
    let mut trace = execution::parse_trace(runtime)?;
    debug_log!("[incr] timing: parse_trace {:.3}s", t_parse.elapsed().as_secs_f64());
    trace.apply_effect_policy(config.effect_policy);
    let mut read_dependencies = if config.observe_command.is_some() {
        trace
            .reads
            .iter()
            .chain(trace.writes.iter())
            .map(|path| {
                (
                    path.clone(),
                    trace.initial_dependencies.get(path).cloned().unwrap_or_else(|| {
                        debug_log!(
                            "[incr] command cache: dependency report omitted {} (read={}, write={})",
                            path.display(),
                            trace.reads.contains(path),
                            trace.writes.contains(path)
                        );
                        if path.ancestors().skip(1).any(|parent| {
                            matches!(
                                trace.initial_dependencies.get(parent),
                                Some(crate::cache::DependencyKey::DoesNotExist)
                            )
                        }) {
                            crate::cache::DependencyKey::DoesNotExist
                        } else {
                            crate::cache::DependencyKey::Uncacheable
                        }
                    }),
                )
            })
            .collect()
    } else {
        dependency::get_read_dependencies(&trace.reads, &trace.writes)?
    };
    trace.drop_recorded_alias_barriers(config.effect_policy, &read_dependencies);
    if !trace.replay_barriers.is_empty() {
        debug_log!(
            "[incr] command cache: recording replay barriers: {:?}",
            trace.replay_barriers
        );
    }
    let replaced_paths = trace
        .writes
        .iter()
        .filter(|path| {
            fs::symlink_metadata(path).is_ok_and(|metadata| {
                metadata.is_file()
                    && trace.initial_file_ids.get(*path) != Some(&(metadata.dev(), metadata.ino()))
            })
        })
        .cloned()
        .collect();
    let mut write_set = trace.writes;
    match &runtime.kind {
        RuntimeType::Sandbox(directory) => {
            cache.extract_sandbox_output_from(directory)?;
            if !write_set.is_empty() {
                cache.commit_output()?;
            }
        }
        RuntimeType::Observe(_) | RuntimeType::TraceFile(_) if config.observe_command.is_some() => {
            let t_out = std::time::Instant::now();
            if !config.disable_cache
                && trace.replay_barriers.is_empty()
                && let Err(error) =
                    cache.capture_observe_output(&write_set, &replaced_paths, &read_dependencies)
            {
                debug_log!("[incr] command cache: cannot capture output: {error:#}");
                debug_log!("Cannot capture output for reuse: {error:#}");
                trace.replay_barriers.push("uncapturable-output".to_owned());
            }
            // Live effects are already applied; capture them without replaying.
            debug_log!("[incr] timing: capture_observe_output {:.3}s", t_out.elapsed().as_secs_f64());
        }
        _ => {}
    }
    if config.observe_command.is_none() {
        dependency::filter_dependencies(&mut read_dependencies, &mut write_set)?;
    }

    let cache_data = CacheData {
        replay_barriers: trace.replay_barriers,
        dependency_report_complete: trace.dependency_report_complete,
        incomplete_reasons: trace.dependency_report_incomplete_reasons,
        exit_code,
        read_dependencies,
        write_outputs: write_set,
        compressed_output: config.compress_output,
        stdout_file: None,
    };

    for (source, destination) in [
        (&runtime.stdout_file, cache.get_stdout_file()),
        (&runtime.stderr_file, cache.get_stderr_file()),
    ] {
        if source != &destination {
            fs::rename(source, destination)?;
        }
    }
    Ok(cache_data)
}
