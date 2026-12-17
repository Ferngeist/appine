use super::*;
use crate::cgroup;
use crate::cred::MAY_EXEC;
use crate::fd::{oflags, FileKind, OpenFile};
use crate::kernel::Tid;
use crate::pipe::{self, PipeEnd};
use std::collections::VecDeque;

/// The unprivileged guest user of service jobs; workspace jobs run as guest root.
pub(super) const GUEST_ID: u32 = 65534;

pub(crate) struct JobCapture {
    pub(super) cgroup: u64,
    output: Output,
    stopped: bool,
}

enum Output {
    Pipe(PipeEnd),
    Sealed(VecDeque<u8>),
}

impl JobCapture {
    pub(super) fn create(k: &mut Kernel, tid: Tid) -> Result<(Self, FdTable), Errno> {
        let cgroup = k.cgroups.mkdir(
            cgroup::ROOT,
            format!("porthole-job-{tid}").as_bytes(),
            &Cred::root(),
            0o755,
        )?;
        let (input, closed) = PipeEnd::pair(pipe::PIPE_CAPACITY);
        drop(closed);
        let (output, writer) = PipeEnd::pair(pipe::PIPE_CAPACITY);
        let input = OpenFile::new(FileKind::Pipe(input), oflags::O_RDONLY);
        let writer = OpenFile::new(FileKind::Pipe(writer), oflags::O_WRONLY);
        let mut fds = FdTable::new();
        fds.install_at(0, input, false, crate::fd::MAX_FDS).unwrap();
        fds.install_at(1, writer.clone(), false, crate::fd::MAX_FDS).unwrap();
        fds.install_at(2, writer, false, crate::fd::MAX_FDS).unwrap();
        Ok((
            Self {
                cgroup,
                output: Output::Pipe(output),
                stopped: false,
            },
            fds,
        ))
    }

    fn seal(&mut self) {
        let Output::Pipe(output) = &self.output else {
            unreachable!()
        };
        let mut pipe = output.pipe.borrow_mut();
        // An fd passed outside the group cannot keep the job alive or alter its final offset.
        let len = pipe.bytes().len();
        let tail = pipe.snapshot(len).into();
        if !pipe.splicing {
            pipe.consume_no_wake(len, false);
        }
        drop(pipe);
        self.output = Output::Sealed(tail);
    }
}

pub(super) fn resolve_cwd(vfs: &Vfs, cred: &Cred, path: &[u8]) -> Result<Node, Errno> {
    if path.starts_with(b"/") {
        return Err(Errno::EINVAL);
    }
    let mut dir = Node::ROOT;
    for part in std::iter::once(b"workspace".as_slice()).chain(
        path.split(|&b| b == b'/')
            .filter(|p| !p.is_empty() && *p != b"."),
    ) {
        if part == b".." || part.contains(&0) {
            return Err(Errno::EINVAL);
        }
        let next = vfs.resolve(
            &crate::pseudo::Offline::Boot,
            cred,
            &Node::ROOT,
            &dir,
            part,
            false,
        )?;
        // Do not cross symlinks, mounted aliases or pseudo directories.
        let Node::Store(mount, ino) = next else {
            return Err(Errno::ENOTDIR);
        };
        let stat = vfs.store().attrs(ino)?;
        if mount != Node::ROOT.mnt() || !stat.is_dir() {
            return Err(Errno::ENOTDIR);
        }
        cred.permission(&stat, MAY_EXEC)?;
        dir = next;
    }
    Ok(dir)
}

/// Extra launch environment from the host: `NAME=VALUE`, bounded, no NUL and no host-owned names.
/// The host validates the signed settings first; this repeats the boundary checks in the guest.
fn validate_extra_env(extra: Vec<Vec<u8>>) -> Option<Vec<Vec<u8>>> {
    const RESERVED: [&[u8]; 4] = [b"PATH", b"HOME", b"USER", b"PORTHOLE_DATA"];
    if extra.len() > 32 {
        return None;
    }
    let mut total = 0usize;
    let mut names: Vec<&[u8]> = Vec::with_capacity(extra.len());
    for entry in &extra {
        let split = entry.iter().position(|&b| b == b'=')?;
        let name = &entry[..split];
        if name.is_empty()
            || name.len() > 64
            || !matches!(name[0], b'A'..=b'Z' | b'a'..=b'z' | b'_')
            || !name.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'_')
            || RESERVED.contains(&name)
            || names.contains(&name)
            || entry.len() > 1089
            || entry.contains(&0)
        {
            return None;
        }
        names.push(name);
        total += entry.len();
    }
    if total > 4096 {
        return None;
    }
    Some(extra)
}

impl Machine {
    /// Starts a noninteractive job as guest root in a fresh guest cgroup, with no Android stdio
    /// descriptors.
    pub fn spawn_workspace_job(&self, argv: Vec<Vec<u8>>, cwd: &[u8]) -> Result<u32, RunError> {
        // Limits and the leading-dash check apply to the caller's argv, not the constant wrapper.
        if argv.is_empty()
            || argv.len() > 64
            || argv[0].is_empty()
            || argv[0][0] == b'-'
            || argv.iter().any(|arg| arg.len() > 4096 || arg.contains(&0))
            || argv.iter().map(Vec::len).sum::<usize>() > 16 * 1024
            || cwd.len() > 1024
        {
            return Err(RunError::Io(io::Error::from_raw_os_error(Errno::EINVAL.0)));
        }
        // The script is constant. The executable and arguments are only positional parameters.
        let program = b"/bin/busybox";
        let argv = [
            program.as_slice(),
            b"sh",
            b"-c",
            b"exec \"$@\"",
            b"porthole",
        ]
        .into_iter()
        .map(<[u8]>::to_vec)
        .chain(argv)
        .collect::<Vec<_>>();
        let env = [
            b"PATH=/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin".to_vec(),
            b"HOME=/workspace".to_vec(),
            b"USER=root".to_vec(),
        ];
        crate::bug::host_call("Machine::spawn_workspace_job", || {
            self.spawn_process(program, &argv, &env, Stdio::Host, None, Some(cwd), false)
        })
        .unwrap_or(Err(RunError::Internal))
    }

    /// Starts one service process from a verified payload directory: the fixed launcher only
    /// `exec`s the signed argv (no interpolation), argv[0] is looked up in the payload directory
    /// first, and the environment carries the service's private data directory plus the host's
    /// validated managed entries. The process runs as the guest nobody in its own cgroup, with
    /// captured stdio and no Android fds.
    pub fn spawn_service_job(
        &self,
        argv: Vec<Vec<u8>>,
        cwd: &[u8],
        data: &[u8],
        extra_env: Vec<Vec<u8>>,
    ) -> Result<u32, RunError> {
        // Limits and the leading-dash check apply to the caller's argv, not the constant wrapper.
        if argv.is_empty()
            || argv.len() > 64
            || argv[0].is_empty()
            || argv[0][0] == b'-'
            || argv.iter().any(|arg| arg.len() > 4096 || arg.contains(&0))
            || argv.iter().map(Vec::len).sum::<usize>() > 16 * 1024
            || cwd.len() > 1024
            || data.len() > 1024
            || !data.starts_with(b"/")
            || data.contains(&0)
        {
            return Err(RunError::Io(io::Error::from_raw_os_error(Errno::EINVAL.0)));
        }
        let Some(extra_env) = validate_extra_env(extra_env) else {
            return Err(RunError::Io(io::Error::from_raw_os_error(Errno::EINVAL.0)));
        };
        let program = b"/bin/busybox";
        let argv = [
            program.as_slice(),
            b"sh",
            b"-c",
            b"exec \"$@\"",
            b"porthole",
        ]
        .into_iter()
        .map(<[u8]>::to_vec)
        .chain(argv)
        .collect::<Vec<_>>();
        // Only the payload directory is searched for argv[0], and nothing from Android or another
        // workload is in the environment.
        let mut path = b"PATH=/workspace/".to_vec();
        path.extend_from_slice(cwd);
        path.extend_from_slice(b":/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin");
        let mut home = b"HOME=".to_vec();
        home.extend_from_slice(data);
        let mut guest_data = b"PORTHOLE_DATA=".to_vec();
        guest_data.extend_from_slice(data);
        let mut env = vec![path, home, b"USER=nobody".to_vec(), guest_data];
        env.extend(extra_env);
        crate::bug::host_call("Machine::spawn_service_job", || {
            self.spawn_process(program, &argv, &env, Stdio::Host, None, Some(cwd), true)
        })
        .unwrap_or(Err(RunError::Internal))
    }

    /// Whether the service's private in-process TCP listener is bound on `127.0.0.1:port`.
    /// This inspects the listener only; it does not connect or consume a backlog slot.
    pub fn service_listening(&self, port: u16) -> bool {
        let k = self.shared.lock();
        crate::service_bridge::listening(&k, port)
    }

    /// Bridges one end of a host socketpair to the private guest listener on `127.0.0.1:port`
    /// until both directions have ended. Takes ownership of `fd` and closes it.
    pub fn bridge_service(&self, port: u16, fd: std::os::fd::OwnedFd) {
        crate::service_bridge::relay(&self.shared, fd, port);
    }

    /// Sends SIGTERM to the service's process group: the bounded grace period before the stop
    /// poll's cgroup kill.
    pub fn terminate_service_job(&self, pid: u32) -> Result<(), Errno> {
        let k = self.shared.lock();
        if !k.workspace_jobs.contains_key(&(pid as Tid)) {
            return Err(Errno::ESRCH);
        }
        signal::send_to_group(
            &k,
            pid as Tid,
            Signal::TERM,
            crate::signal::SigInfo::kill(crate::signal::code::SI_USER, INIT, 0),
        );
        Ok(())
    }

    /// A terminal update is returned once, after cgroup removal and the last output byte.
    pub fn poll_workspace_job(
        &self,
        pid: u32,
        stop: bool,
        buf: &mut [u8],
    ) -> Result<(usize, Option<(ExitStatus, bool)>), Errno> {
        let tid = pid as Tid;
        let mut k = self.shared.lock();
        let capture = k.workspace_jobs.get_mut(&tid).ok_or(Errno::ESRCH)?;
        let cgroup = capture.cgroup;
        if matches!(capture.output, Output::Pipe(_)) {
            let stopping = capture.stopped;
            match cgroup::rmdir(&mut k, cgroup) {
                Ok(()) => k.workspace_jobs.get_mut(&tid).unwrap().seal(),
                Err(Errno::EBUSY) if stopping || stop => {
                    // Repeat while populated, including a fork already in flight at the first kill.
                    k.workspace_jobs.get_mut(&tid).unwrap().stopped = true;
                    cgroup::kill(&mut k, cgroup);
                }
                Err(Errno::EBUSY) => (),
                Err(e) => return Err(e),
            }
        }
        let capture = k.workspace_jobs.get_mut(&tid).unwrap();
        let (count, complete) = match &mut capture.output {
            Output::Pipe(output) => {
                let mut pipe = output.pipe.borrow_mut();
                let count = if pipe.splicing { 0 } else { pipe.copy_out(buf) };
                if count != 0 && pipe.consume_no_wake(count, false) {
                    crate::kernel::request_wake_object(pipe::object(&output.pipe));
                }
                (count, false)
            }
            Output::Sealed(tail) => (drain(tail, buf), tail.is_empty()),
        };
        if complete {
            let stopped = capture.stopped;
            k.workspace_jobs.remove(&tid);
            let exit = k.watched.remove(&tid).flatten().ok_or(Errno::EIO)?;
            return Ok((count, Some((exit, stopped))));
        }
        Ok((count, None))
    }
}

fn drain(source: &mut VecDeque<u8>, dest: &mut [u8]) -> usize {
    let count = source.len().min(dest.len());
    for (out, input) in dest.iter_mut().zip(source.drain(..count)) {
        *out = input;
    }
    count
}
