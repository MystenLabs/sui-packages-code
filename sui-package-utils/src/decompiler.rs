//! Runs the move-decompiler on a single module, with a memory and a time limit.
//!
//! Memory use of the decompiler grows steeply with the size of a module's largest function. A
//! ~50 KB module can need more than 13 GB, which is enough to take down a CI runner.

use std::io::{self, Read};
use std::os::unix::process::ExitStatusExt;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use thiserror::Error;

const MAX_STDERR_CHARS: usize = 300;

#[derive(clap::Args, Clone, Debug)]
pub struct DecompilerLimits {
    /// Address space limit for each move-decompiler process, in MiB. Only enforced on Linux.
    #[arg(long = "decompiler-max-memory-mb", default_value_t = 5120)]
    pub max_memory_mb: u64,
    /// Time limit for each move-decompiler process, in seconds.
    #[arg(long = "decompiler-timeout-secs", default_value_t = 120)]
    pub timeout_secs: u64,
}

#[derive(Error, Debug)]
pub enum DecompilerError {
    /// The decompiler could not be run at all, so no other module would work either.
    #[error("could not run move-decompiler: {0}")]
    Io(#[from] io::Error),
    #[error("timed out after {0}s")]
    TimedOut(u64),
    /// The decompiler ran into the memory limit, or was killed by the kernel.
    #[error("out of memory, {status}: {stderr}")]
    OutOfMemory { status: ExitStatus, stderr: String },
    #[error("{status}: {stderr}")]
    Failed { status: ExitStatus, stderr: String },
}

/// Returns the decompiled source of the module at `bytecode_path`.
pub fn decompile_module(
    move_decompiler_path: &Path,
    bytecode_path: &Path,
    limits: &DecompilerLimits,
) -> Result<Vec<u8>, DecompilerError> {
    let mut command = Command::new(move_decompiler_path);
    command.arg("--bytecode").arg(bytecode_path);
    run_with_limits(command, limits)
}

fn run_with_limits(
    mut command: Command,
    limits: &DecompilerLimits,
) -> Result<Vec<u8>, DecompilerError> {
    limit_memory(&mut command, limits.max_memory_mb);
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    // Drain both pipes on their own threads so that the child never blocks on a full pipe.
    let mut stdout_pipe = child.stdout.take().expect("stdout is piped");
    let mut stderr_pipe = child.stderr.take().expect("stderr is piped");
    let (stdout_sender, stdout_receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut stdout = Vec::new();
        let result = stdout_pipe.read_to_end(&mut stdout).map(|_| stdout);
        let _ = stdout_sender.send(result);
    });
    let stderr_reader = thread::spawn(move || {
        let mut stderr = Vec::new();
        let _ = stderr_pipe.read_to_end(&mut stderr);
        stderr
    });

    // stdout reaches end of file when the child exits.
    let stdout = match stdout_receiver.recv_timeout(Duration::from_secs(limits.timeout_secs)) {
        Ok(stdout) => stdout,
        Err(_) => {
            child.kill()?;
            child.wait()?;
            return Err(DecompilerError::TimedOut(limits.timeout_secs));
        }
    };
    let status = child.wait()?;
    if !status.success() {
        let stderr = summarize_stderr(&stderr_reader.join().unwrap_or_default());
        return Err(if is_out_of_memory(&status, &stderr) {
            DecompilerError::OutOfMemory { status, stderr }
        } else {
            DecompilerError::Failed { status, stderr }
        });
    }
    Ok(stdout?)
}

#[cfg(target_os = "linux")]
fn limit_memory(command: &mut Command, max_memory_mb: u64) {
    use std::os::unix::process::CommandExt;

    let bytes = max_memory_mb.saturating_mul(1024 * 1024) as libc::rlim_t;
    let memory_limit = libc::rlimit {
        rlim_cur: bytes,
        rlim_max: bytes,
    };
    // A process that runs into the memory limit aborts, and would leave a core dump as large as the
    // limit. 1 turns off all core dumps, while 0 has no effect on those piped to a crash handler.
    let core_limit = libc::rlimit {
        rlim_cur: 1,
        rlim_max: 1,
    };
    // SAFETY: the closure runs between fork and exec, where only async-signal-safe calls are
    // allowed. It only calls setrlimit and reads errno, and does not allocate.
    unsafe {
        command.pre_exec(move || {
            // Best effort, this fails if the hard limit is already 0.
            libc::setrlimit(libc::RLIMIT_CORE, &core_limit);
            if libc::setrlimit(libc::RLIMIT_AS, &memory_limit) == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        });
    }
}

// macOS rejects RLIMIT_AS with EINVAL, which would make every spawn fail.
#[cfg(not(target_os = "linux"))]
fn limit_memory(_command: &mut Command, _max_memory_mb: u64) {}

/// A failed allocation makes a Rust program print this message and abort. The kernel's
/// out-of-memory killer sends SIGKILL.
fn is_out_of_memory(status: &ExitStatus, stderr: &str) -> bool {
    stderr.contains("memory allocation of ") || status.signal() == Some(libc::SIGKILL)
}

/// Joins stderr into one short line. The input modules are untrusted and the result is logged by
/// GitHub Actions, which treats lines starting with `::` as commands.
fn summarize_stderr(stderr: &[u8]) -> String {
    let stderr = String::from_utf8_lossy(stderr);
    stderr
        .split(|c: char| c.is_control())
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" | ")
        .chars()
        .take(MAX_STDERR_CHARS)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn run(
        script: &str,
        max_memory_mb: u64,
        timeout_secs: u64,
    ) -> Result<Vec<u8>, DecompilerError> {
        let mut command = Command::new("sh");
        command.arg("-c").arg(script);
        run_with_limits(
            command,
            &DecompilerLimits {
                max_memory_mb,
                timeout_secs,
            },
        )
    }

    #[test]
    fn returns_stdout_on_success() {
        assert_eq!(run("echo module", 1024, 30).unwrap(), b"module\n");
    }

    #[test]
    fn does_not_deadlock_on_output_larger_than_a_pipe() {
        let script = "head -c 1000000 /dev/zero; head -c 1000000 /dev/zero >&2";
        assert_eq!(run(script, 1024, 30).unwrap().len(), 1_000_000);
    }

    #[test]
    fn reports_failure_even_if_there_is_output() {
        let err = run(
            "echo partial; echo 'undefined struct' >&2; exit 101",
            1024,
            30,
        )
        .unwrap_err();
        assert!(matches!(err, DecompilerError::Failed { .. }), "{err}");
        let message = err.to_string();
        assert!(message.contains("101"), "{message}");
        assert!(message.contains("undefined struct"), "{message}");
    }

    #[test]
    fn kills_the_process_on_timeout() {
        let start = Instant::now();
        let err = run("exec sleep 30", 1024, 1).unwrap_err();
        assert!(matches!(err, DecompilerError::TimedOut(1)), "{err}");
        assert!(start.elapsed() < Duration::from_secs(15));
    }

    #[test]
    fn missing_binary_is_an_io_error() {
        let limits = DecompilerLimits {
            max_memory_mb: 1024,
            timeout_secs: 30,
        };
        let err = decompile_module(
            Path::new("/nonexistent/move-decompiler"),
            Path::new("module.mv"),
            &limits,
        )
        .unwrap_err();
        assert!(matches!(err, DecompilerError::Io(_)), "{err}");
    }

    #[test]
    fn recognizes_running_out_of_memory() {
        for script in [
            "echo 'memory allocation of 9232 bytes failed' >&2; kill -ABRT $$",
            "kill -KILL $$",
        ] {
            let err = run(script, 1024, 30).unwrap_err();
            assert!(matches!(err, DecompilerError::OutOfMemory { .. }), "{err}");
        }
        let err = run("kill -ABRT $$", 1024, 30).unwrap_err();
        assert!(matches!(err, DecompilerError::Failed { .. }), "{err}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn enforces_the_memory_limit() {
        let script = "x=$(head -c 200000000 /dev/zero | tr '\\0' a); echo ${#x}";
        assert_eq!(run(script, 4096, 60).unwrap(), b"200000000\n");
        let err = run(script, 100, 60).unwrap_err();
        assert!(matches!(err, DecompilerError::Failed { .. }), "{err}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn does_not_dump_core() {
        let message = run("kill -ABRT $$", 1024, 30).unwrap_err().to_string();
        assert!(message.contains("SIGABRT"), "{message}");
        assert!(!message.contains("core dumped"), "{message}");
    }

    #[test]
    fn stderr_summary_is_one_short_line() {
        assert_eq!(
            summarize_stderr(b"panicked at x.rs:1:\r\n::warning::hi\n\n"),
            "panicked at x.rs:1: | ::warning::hi"
        );
        assert_eq!(
            summarize_stderr("é".repeat(1000).as_bytes())
                .chars()
                .count(),
            MAX_STDERR_CHARS
        );
    }
}
