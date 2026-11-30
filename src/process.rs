//! Child processes must not share the TUI's controlling terminal.
use std::process::{Child, Command};

/// Redirecting stdin is insufficient: password prompts can open `/dev/tty` directly,
/// consume TUI keystrokes, write over its buffers and change its terminal modes.
/// A new session has no controlling terminal and also gives us a private process group.
pub fn detach_terminal(command: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: setsid is async-signal-safe; the closure does not allocate or take locks.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    #[cfg(not(unix))]
    let _ = command;
}

/// For a child created by `detach_terminal`, kill its descendants as well as the shell.
pub fn kill_group(child: &mut Child) {
    kill_process_group(child.id());
    // Also try the child directly if it has already changed its process group.
    let _ = child.kill();
}

/// The group id stays available even after an async wait has reaped its shell.
pub fn kill_process_group(pid: u32) {
    #[cfg(unix)]
    {
        // SAFETY: the child pid is a valid process group id; no pointers are involved.
        unsafe {
            libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    let _ = pid;
}
