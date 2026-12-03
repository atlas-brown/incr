use std::fmt::{Display, Error as FormatError, Formatter};
use std::path::{Path, PathBuf};

pub(crate) const DEFAULT_TRY_PATH: &str = "incr/src/scripts/try.sh";
pub(crate) const STRACE_COMMAND: &str = "strace";
pub(crate) const BASH_COMMAND: &str = "bash";
pub(crate) const DEFAULT_CACHE_PATH: &str = "incr/cache";
pub(crate) const INTROSPECT_DIRECTORY: &str = "introspect";

pub(crate) const DATA_FILE: &str = "data";
pub(crate) const STDOUT_FILE: &str = "stdout.incr";
pub(crate) const STDERR_FILE: &str = "stderr.incr";
pub(crate) const DEBUG_FILE: &str = "debug_info.json";

pub(crate) const TRACE_FILE: &str = "trace.txt";
pub(crate) const OBSERVE_TRACE_FILE: &str = "observe.json";
pub(crate) const SANDBOX_DIRECTORY: &str = "sandbox";
pub(crate) const OUTPUT_DIRECTORY: &str = "outputs";
pub(crate) const COMMIT_DIRECTORY: &str = "commit";

pub(crate) const CHUNK_WORKERS: usize = 4;
pub(crate) const CHUNK_SIZES: ChunkSizes = ChunkSizes {
    minimum: 1_000_000,
    average: 4_000_000,
    maximum: 16_000_000,
};
pub(crate) const COMPRESSION_LEVEL: i32 = 1;
pub(crate) const BUFFER_SIZE: usize = 65_536;
pub(crate) const PARALLEL_SIZE: usize = 1000;

pub(crate) const SUDO_SANDBOX: bool = true;
pub(crate) const DEBUG: bool = false;
pub(crate) const DEBUG_LOGS: bool = DEBUG;
pub(crate) const DEBUG_LOG_PATH: &str = "incr/debug_log.txt";

pub(crate) const EXCLUDED_VARIABLES: &[&str] = &[
    "CARGO_MAKEFLAGS",
    "EXECID",
    "GIT_ASKPASS",
    "IGNORE_FILE",
    "INCR_DEBUG_CACHE",
    "INCR_DOCKER_DEPENDENCY_REPORT",
    "LOWER_DIRS",
    "SANDBOX_DIR",
    "SHLVL",
    "SSH_CLIENT",
    "SSH_CONNECTION",
    "START_DIR",
    "TRY_COMMAND",
    "TRY_EXIT_STATUS",
    "TRY_IGNORE_FILE",
    "UNION_HELPER",
    "UPDATED_DIRS_AND_MOUNTS",
    "VSCODE_GIT_ASKPASS_EXTRA_ARGS",
    "VSCODE_GIT_ASKPASS_MAIN",
    "VSCODE_GIT_ASKPASS_NODE",
    "VSCODE_GIT_IPC_HANDLE",
    "VSCODE_IPC_HOOK_CLI",
    "VSCODE_PYTHON_AUTOACTIVATE_GUARD",
    "XDG_RUNTIME_DIR",
    "XDG_SESSION_CLASS",
    "XDG_SESSION_ID",
    "XDG_SESSION_TYPE",
    "_",
    "chroot_executable",
    "script_to_execute",
    "try_mount_log",
    "DIRS_AND_MOUNTS",
];
pub(crate) const EXCLUDED_PATHS: &[&str] = &["/proc"];
pub(crate) const DYNAMIC_EXCLUDED_PATHS: &[&str] = &["/tmp"];

/// Virtual filesystem paths are excluded; ordinary /tmp inputs remain dependencies.
pub(crate) const OBSERVE_READ_EXCLUDED_PATHS: &[&str] = &["/dev", "/proc", "/sys"];

#[derive(Clone, Debug)]
pub(crate) struct Config {
    pub(crate) try_command: String,
    pub(crate) cache_directory: PathBuf,
    pub(crate) disable_cache: bool,
    pub(crate) trace_type: TraceType,
    pub(crate) observe_command: Option<String>,
    pub(crate) observe_detach_executable: Option<String>,
    /// Use the eBPF observation backend (`observe --ebpf`) instead of ptrace.
    pub(crate) observe_ebpf: bool,

    pub(crate) effect_policy: EffectPolicy,
    pub(crate) assume_text: bool,
    pub(crate) batch_executor: bool,
    pub(crate) short_circuit: bool,
    pub(crate) compress_output: bool,
    pub(crate) full_tracing: bool,
    pub(crate) enable_annotations: bool,
    pub(crate) skip_introspection: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum TraceType {
    Sandbox,
    TraceFile,
    Observe,
    Nothing,
}

impl Display for TraceType {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> Result<(), FormatError> {
        match self {
            Self::Sandbox => write!(formatter, "Sandbox"),
            Self::TraceFile => write!(formatter, "TraceFile"),
            Self::Observe => write!(formatter, "Observe"),
            Self::Nothing => write!(formatter, "Nothing"),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ChunkSizes {
    pub(crate) minimum: usize,
    pub(crate) average: usize,
    pub(crate) maximum: usize,
}

/// Whether intermediate regular-file states are part of the execution contract.
#[derive(Clone, Copy, Debug, Eq, PartialEq, clap::ValueEnum, bincode::Encode)]
pub(crate) enum EffectPolicy {
    Live,
    #[value(name = "final")]
    FinalOutputs,
}

/// incr-docker's auto-cache dirs (`INCR_DOCKER_CACHE_PATHS`, colon-separated).
pub(crate) fn docker_cache_paths() -> Vec<PathBuf> {
    std::env::var_os("INCR_DOCKER_CACHE_PATHS")
        .map(|paths| {
            std::env::split_paths(&paths)
                .filter(|path| path.is_absolute() && path != Path::new("/"))
                .collect()
        })
        .unwrap_or_default()
}

/// Dirs whose listing is not an input (`INCR_UNLISTED_DIRS`, colon-separated), e.g. rustc's `-L` dirs.
pub(crate) fn unlisted_dirs() -> Vec<PathBuf> {
    std::env::var_os("INCR_UNLISTED_DIRS")
        .map(|paths| std::env::split_paths(&paths).filter(|path| path.is_absolute()).collect())
        .unwrap_or_default()
}

/// A dependency inside a cache dir, or the absence of a cache dir's ancestor.
pub(crate) fn is_cache_dependency(path: &Path, absent: bool, cache_paths: &[PathBuf]) -> bool {
    cache_paths
        .iter()
        .any(|root| path.starts_with(root) || (absent && root.starts_with(path)))
}

#[cfg(test)]
mod cache_path_tests {
    use super::*;

    #[test]
    fn cache_dependencies_are_inside_or_absent_ancestors() {
        let roots = [PathBuf::from("/root/.cache/uv")];
        assert!(is_cache_dependency(Path::new("/root/.cache/uv/.tmp1/x.py"), false, &roots));
        assert!(is_cache_dependency(Path::new("/root/.cache"), true, &roots));
        assert!(!is_cache_dependency(Path::new("/root/.cache"), false, &roots));
        assert!(!is_cache_dependency(Path::new("/root/.cache/uvx"), false, &roots));
    }
}
