use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use tokio::process::{ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::task::JoinHandle;

use platform::ProcessGuard;

pub const STDIO_CLOSE_GRACE: Duration = Duration::from_millis(300);
const FORCE_KILL_WAIT: Duration = Duration::from_secs(2);

/// Cross-platform process-tree guard.
///
/// - Windows: anonymous Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` (no breakaway),
///   child created `CREATE_SUSPENDED | CREATE_NO_WINDOW`, assigned to the job, then resumed so
///   no descendant can escape the job window.
/// - Unix: child placed in its own process group via `setpgid(0, 0)`; on Linux additionally
///   `PR_SET_PDEATHSIG(SIGKILL)` with a `getppid()` recheck to close the parent-exit race.
pub struct SpawnedChild {
    pid: u32,
    guard: ProcessGuard,
    exit: JoinHandle<std::io::Result<std::process::ExitStatus>>,
}

pub struct SpawnedStdio {
    pub process: SpawnedChild,
    pub stdin: ChildStdin,
    pub stdout: ChildStdout,
    pub stderr: ChildStderr,
}

impl SpawnedChild {
    pub fn spawn_stdio(
        command: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
        cwd: Option<&PathBuf>,
    ) -> Result<SpawnedStdio, String> {
        let mut cmd = Command::new(command);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        for (k, v) in env {
            cmd.env(k, v);
        }

        platform::configure_containment(&mut cmd, command)?;

        let mut child = cmd
            .spawn()
            .map_err(|err| format!("启动 MCP 子进程 '{command}' 失败: {err}"))?;
        let pid = child.id().unwrap_or(0);

        let guard = match platform::assign_after_spawn(&mut child, pid) {
            Ok(g) => g,
            Err(err) => {
                // Containment failed: never leave an uncontained or suspended orphan behind.
                let _ = child.start_kill();
                drop(child);
                return Err(err);
            }
        };

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "MCP 子进程缺少 stdin 管道".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "MCP 子进程缺少 stdout 管道".to_string())?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| "MCP 子进程缺少 stderr 管道".to_string())?;

        let exit = tokio::spawn(async move { child.wait().await });

        Ok(SpawnedStdio {
            process: SpawnedChild { pid, guard, exit },
            stdin,
            stdout,
            stderr,
        })
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn is_exited(&self) -> bool {
        self.exit.is_finished()
    }

    async fn wait_exit(&mut self, timeout: Duration) -> bool {
        if self.exit.is_finished() {
            let _ = (&mut self.exit).await;
            return true;
        }
        match tokio::time::timeout(timeout, &mut self.exit).await {
            Ok(_) => true,
            Err(_) => false,
        }
    }

    /// Graceful tree shutdown. Caller must drop child stdin first so well-behaved
    /// servers can exit on EOF within `grace`.
    pub async fn shutdown(&mut self, grace: Duration) {
        if self.wait_exit(grace).await {
            // Root exited; still sweep any stray descendants in the job/process group.
            self.guard.terminate_tree();
            return;
        }
        #[cfg(windows)]
        {
            self.guard.terminate_tree();
            let _ = self.wait_exit(FORCE_KILL_WAIT).await;
        }
        #[cfg(unix)]
        {
            self.guard.signal_tree(libc::SIGTERM);
            if self.wait_exit(grace).await {
                self.guard.terminate_tree();
                return;
            }
            self.guard.signal_tree(libc::SIGKILL);
            let _ = self.wait_exit(FORCE_KILL_WAIT).await;
        }
    }
}

impl Drop for SpawnedChild {
    fn drop(&mut self) {
        // Abort the waiter task so the owned Child drops (kill_on_drop) while the
        // job handle / process group guard is still alive.
        self.exit.abort();
        self.guard.terminate_tree();
    }
}

#[cfg(windows)]
mod platform {
    use std::io;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle, RawHandle};

    use tokio::process::{Child, Command};
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::Threading::{CREATE_NO_WINDOW, CREATE_SUSPENDED};

    #[link(name = "ntdll")]
    extern "system" {
        fn NtResumeProcess(process_handle: HANDLE) -> i32;
    }

    pub struct ProcessGuard {
        job: JobObject,
    }

    struct JobObject {
        handle: OwnedHandle,
    }

    impl JobObject {
        fn create() -> io::Result<Self> {
            let handle = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
            if handle.is_null() {
                return Err(io::Error::last_os_error());
            }
            let handle = unsafe { OwnedHandle::from_raw_handle(handle as RawHandle) };
            let job = Self { handle };
            job.set_kill_on_close()?;
            Ok(job)
        }

        fn set_kill_on_close(&self) -> io::Result<()> {
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
            // Strictly no BREAKAWAY_OK: descendants cannot escape the job.
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = unsafe {
                SetInformationJobObject(
                    self.handle.as_raw_handle() as HANDLE,
                    JobObjectExtendedLimitInformation,
                    (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                    std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
                )
            };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        fn assign(&self, process: HANDLE) -> io::Result<()> {
            let ok = unsafe { AssignProcessToJobObject(self.handle.as_raw_handle() as HANDLE, process) };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        fn terminate(&self) -> io::Result<()> {
            let ok = unsafe { TerminateJobObject(self.handle.as_raw_handle() as HANDLE, 1) };
            if ok == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
    }

    impl ProcessGuard {
        pub fn terminate_tree(&self) {
            if let Err(err) = self.job.terminate() {
                tracing::debug!(error = %err, "TerminateJobObject failed (process may already have exited)");
            }
        }
    }

    impl Drop for ProcessGuard {
        fn drop(&mut self) {
            // Dropping the last job handle with KILL_ON_JOB_CLOSE kills the entire tree,
            // including when the parent process crashes (OS closes the handle).
            let _ = self.job.terminate();
        }
    }

    pub fn configure_containment(cmd: &mut Command, _command: &str) -> Result<(), String> {
        cmd.creation_flags(CREATE_NO_WINDOW | CREATE_SUSPENDED)
            .kill_on_drop(true);
        Ok(())
    }

    pub fn assign_after_spawn(child: &mut Child, _pid: u32) -> Result<ProcessGuard, String> {
        let job = JobObject::create().map_err(|err| format!("创建 Windows Job Object 失败: {err}"))?;
        let raw: RawHandle = child
            .raw_handle()
            .ok_or_else(|| "MCP 子进程缺少进程句柄".to_string())?;
        job.assign(raw as HANDLE)
            .map_err(|err| format!("绑定 MCP 子进程到 Job Object 失败: {err}"))?;
        let status = unsafe { NtResumeProcess(raw as HANDLE) };
        if status < 0 {
            return Err(format!("恢复 MCP 挂起子进程失败: NTSTATUS {status:#x}"));
        }
        Ok(ProcessGuard { job })
    }
}

#[cfg(unix)]
mod platform {
    use std::io;

    use tokio::process::{Child, Command};

    pub struct ProcessGuard {
        pgid: libc::pid_t,
    }

    impl ProcessGuard {
        pub fn signal_tree(&self, signal: i32) {
            if self.pgid > 0 {
                // SAFETY: negative pid targets the child's own process group only.
                unsafe {
                    libc::kill(-self.pgid, signal);
                }
            }
        }

        pub fn terminate_tree(&self) {
            self.signal_tree(libc::SIGKILL);
        }
    }

    impl Drop for ProcessGuard {
        fn drop(&mut self) {
            self.terminate_tree();
        }
    }

    #[cfg(target_os = "linux")]
    fn linux_parent_death_setup(parent_pid: libc::pid_t) -> io::Result<()> {
        // SAFETY: prctl(PR_SET_PDEATHSIG) is async-signal-safe after fork.
        let rc = unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) };
        if rc != 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { libc::getppid() } != parent_pid {
            // Parent already exited before pdeathsig was armed.
            unsafe { libc::_exit(1) };
        }
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    fn linux_parent_death_setup(_parent_pid: libc::pid_t) -> io::Result<()> {
        Ok(())
    }

    pub fn configure_containment(cmd: &mut Command, _command: &str) -> Result<(), String> {
        let parent_pid = unsafe { libc::getpid() };
        // SAFETY: setpgid/prctl are async-signal-safe and only touch the child process.
        unsafe {
            cmd.pre_exec(move || {
                if libc::setpgid(0, 0) != 0 {
                    return Err(io::Error::last_os_error());
                }
                linux_parent_death_setup(parent_pid)
            });
        }
        Ok(())
    }

    pub fn assign_after_spawn(child: &mut Child, pid: u32) -> Result<ProcessGuard, String> {
        let pgid = pid as libc::pid_t;
        if pgid <= 0 {
            return Err("MCP 子进程缺少有效 PID".to_string());
        }
        Ok(ProcessGuard { pgid })
    }
}
