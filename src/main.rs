#![deny(rust_2018_idioms)]

mod annotation;
mod cache;
mod command;
mod config;
mod effect_gate;
mod execution;
mod ops;
mod scripts;

use anyhow::{Result, anyhow};
use clap::Parser;
use std::collections::HashMap;
use std::env;
use std::io::IsTerminal;
use std::path::PathBuf;
use std::process;

use crate::command::Command;
use crate::config::Config;
use crate::config::{DEFAULT_CACHE_PATH, DEFAULT_TRY_PATH};
use crate::execution::{batch_executor, chunk_executor, skip_executor, stream_executor};
use crate::ops::{ExitCode, FAILURE_CODE, SUCCESS_CODE};

#[derive(Clone, Debug, Parser)]
struct Arguments {
    #[arg(short = 't', long = "try")]
    try_command: Option<String>,
    #[arg(short = 'c', long = "cache")]
    cache_directory: Option<String>,
    #[arg(long = "no-cache")]
    disable_cache: bool,
    #[arg(long = "observe")]
    observe_command: Option<String>,
    #[arg(long = "observe-detach-executable")]
    observe_detach_executable: Option<String>,
    /// Observe commands with the eBPF backend instead of ptrace.
    #[arg(long = "ebpf", env = "INCR_OBSERVE_EBPF")]
    observe_ebpf: bool,

    #[arg(
        long = "effect-policy",
        env = "INCR_EFFECT_POLICY",
        value_enum,
        default_value = "final"
    )]
    effect_policy: crate::config::EffectPolicy,

    /// Identify files and the executable by content hash.
    #[arg(
        long = "hash-dependencies",
        env = "INCR_HASH_DEPENDENCIES",
        action = clap::ArgAction::Set,
        value_parser = clap::builder::BoolishValueParser::new(),
        num_args = 0..=1,
        default_value = "false",
        default_missing_value = "true"
    )]
    hash_dependencies: bool,

    /// Assume stdin is NUL-free ASCII text for line-wise chunk optimizations.
    #[arg(long = "assume-text", env = "INCR_ASSUME_TEXT")]
    assume_text: bool,

    #[arg(short = 'b', long = "batch_executor")]
    batch_executor: bool,
    #[arg(short = 's', long = "short_circuit")]
    short_circuit: bool,
    #[arg(short = 'z', long = "compress_output")]
    compress_output: bool,
    #[arg(short = 'f', long = "full_tracing")]
    full_tracing: bool,
    #[arg(short = 'a', long = "enable_annotations")]
    enable_annotations: bool,
    #[arg(short = 'o', long = "skip_introspection")]
    skip_introspection: bool,

    #[arg(trailing_var_arg = true)]
    command: Vec<std::ffi::OsString>,
}

#[derive(Clone, Debug)]
struct Input {
    config: Config,
    command: Command,
    environment: HashMap<String, String>,
}

fn main() {
    ops::initialize_log_file();
    // Adopt tracees if a cancelled tracer exits before reaping them.
    if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } != 0 {
        eprintln!(
            "Error: cannot establish child ownership: {}",
            std::io::Error::last_os_error()
        );
        process::exit(FAILURE_CODE.0);
    }
    let result = run();
    command::reap_children();
    match result {
        Ok(exit_code) => process::exit(exit_code.0),
        Err(error) => {
            eprintln!("Error: {error:#}");
            process::exit(FAILURE_CODE.0);
        }
    }
}

fn run() -> Result<ExitCode> {
    let (config, command, environment) = match parse_input()? {
        Some(input) => (input.config, input.command, input.environment),
        None => return Ok(SUCCESS_CODE),
    };
    // Pipes cannot preserve terminal reads, ioctl behavior or interactive output.
    if std::io::stdin().is_terminal()
        || std::io::stdout().is_terminal()
        || std::io::stderr().is_terminal()
        || (!command.inherited_descriptors.is_empty()
            && !command::can_watch_descriptors(&config, &command.inherited_descriptors)
            && !annotation::ignores_inherited_descriptors(&command))
        || (!config.full_tracing && annotation::skip_command(&command, &environment))
    {
        return Err(skip_executor::execute(&command));
    }

    // The eBPF observer reports any use of an inherited fd; a used one keeps the record from being saved.
    if !command.inherited_descriptors.is_empty()
        && command::can_watch_descriptors(&config, &command.inherited_descriptors)
    {
        ops::debug_log!("[incr] watching inherited fds {:?} for use", command.inherited_descriptors);
        command::watch_inherited_descriptors(command.inherited_descriptors.clone());
    }
    let chunk = !config.disable_cache
        && !config.full_tracing
        && config.enable_annotations
        && annotation::chunk_mode(&command, config.assume_text).is_some();
    let command_string = command.join_string()?;
    let result = if chunk {
        chunk_executor::execute(config, command)
    } else if !config.batch_executor {
        stream_executor::execute(&config, &command)
    } else {
        batch_executor::execute(&config, &command)
    };

    match result {
        Ok(code) => Ok(code),
        Err(error) => Err(error.context(format!("({command_string})"))),
    }
}

fn parse_input() -> Result<Option<Input>> {
    let arguments = Arguments::parse();
    if arguments.command.is_empty() {
        return Ok(None);
    }

    let home_directory = || env::home_dir().ok_or_else(|| anyhow!("Could not resolve home directory"));
    let try_command = match arguments.try_command {
        Some(command) => command,
        None => ops::file::path_to_string(&home_directory()?.join(DEFAULT_TRY_PATH))?.to_owned(),
    };
    let cache_directory = match arguments.cache_directory {
        Some(directory) => PathBuf::from(directory),
        None => home_directory()?.join(DEFAULT_CACHE_PATH),
    };

    // Open this process's cache-debug log under the cache directory when
    // runtime debugging is on, before any cache diagnostics are emitted.
    crate::ops::init_cache_log(&cache_directory);
    // Before command::create (the executable key uses it).
    crate::ops::hash_cache::init(arguments.hash_dependencies, &cache_directory);

    // Cache keys currently use UTF-8 strings. Preserve arbitrary Unix bytes by
    // executing such invocations directly instead of rejecting or corrupting them.
    let utf8_arguments = arguments
        .command
        .iter()
        .map(|argument| argument.to_str().map(str::to_owned))
        .collect::<Option<Vec<_>>>();
    let environment = env::vars_os()
        .map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)))
        .collect::<Option<HashMap<_, _>>>();
    let (Some(command_arguments), Some(environment)) = (utf8_arguments, environment) else {
        use std::os::unix::process::CommandExt;
        let error = std::process::Command::new(&arguments.command[0])
            .args(&arguments.command[1..])
            .exec();
        eprintln!("{}: {error}", arguments.command[0].to_string_lossy());
        process::exit(if error.kind() == std::io::ErrorKind::NotFound {
            127
        } else {
            126
        });
    };
    let command = command::create(command_arguments, &environment)?;
    let trace_type = if arguments.full_tracing {
        if arguments.observe_command.is_some() {
            crate::config::TraceType::Observe
        } else {
            crate::config::TraceType::Sandbox
        }
    } else {
        execution::get_trace_type(
            &cache_directory,
            &command,
            arguments.observe_command.as_deref(),
            !arguments.skip_introspection,
        )
    };
    let config = Config {
        try_command,
        cache_directory,
        disable_cache: arguments.disable_cache,
        trace_type,
        observe_command: arguments.observe_command,
        observe_detach_executable: arguments.observe_detach_executable,
        observe_ebpf: arguments.observe_ebpf,

        effect_policy: arguments.effect_policy,
        assume_text: arguments.assume_text,
        batch_executor: arguments.batch_executor,
        short_circuit: arguments.short_circuit,
        compress_output: arguments.compress_output,
        full_tracing: arguments.full_tracing,
        enable_annotations: arguments.enable_annotations,
        skip_introspection: arguments.skip_introspection,
    };

    Ok(Some(Input {
        config,
        command,
        environment,
    }))
}
