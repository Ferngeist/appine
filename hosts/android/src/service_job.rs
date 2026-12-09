use super::*;
use std::os::fd::FromRawFd;

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_ServiceJobNative_spawn<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    argv: JObjectArray<'l>,
    cwd: JString<'l>,
    data: JString<'l>,
    environment: JObjectArray<'l>,
) -> jint {
    guarded!("ServiceJobNative.spawn", throws env, -1, {
        let (Some(m), Some(argv), Some(cwd), Some(data), Some(environment)) = (
            machine(handle),
            strings(&mut env, &argv),
            string(&mut env, &cwd),
            string(&mut env, &data),
            strings(&mut env, &environment),
        ) else {
            return -1;
        };
        // A rejected launch has no guest job; do not return host filesystem diagnostics.
        match m.spawn_service_job(argv, cwd.as_bytes(), data.as_bytes(), environment) {
            Ok(pid) => pid as jint,
            Err(appine_kernel::RunError::Internal) => {
                throw(&mut env, "Guest service supervisor failed during launch");
                -1
            }
            Err(_) => -1,
        }
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_ServiceJobNative_terminate<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    pid: jint,
) -> jint {
    guarded!("ServiceJobNative.terminate", throws env, -1, {
        let Some(m) = machine(handle) else {
            return -1;
        };
        match m.terminate_service_job(pid as u32) {
            Ok(()) => 0,
            // The process already ended; the stop poll will collect its exit.
            Err(appine_kernel::errno::Errno::ESRCH) => 1,
            Err(error) => {
                throw(&mut env, format!("Cannot signal the guest service: {error}"));
                -1
            }
        }
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_ServiceJobNative_listening<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    port: jint,
) -> jboolean {
    guarded!("ServiceJobNative.listening", 0, {
        let Some(m) = machine(handle) else {
            return 0;
        };
        if !(1..=65535).contains(&port) {
            return 0;
        }
        m.service_listening(port as u16) as jboolean
    })
}

/// Runs until both directions of the bridge end; `fd` belongs to the native bridge once this
/// returns 0. A negative return means the caller still owns it.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_ServiceJobNative_bridge<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    port: jint,
    fd: jint,
) -> jint {
    guarded!("ServiceJobNative.bridge", -1, {
        let Some(m) = machine(handle) else {
            return -1;
        };
        if !(1..=65535).contains(&port) || fd < 0 {
            return -1;
        }
        let bridged = std::thread::Builder::new()
            .name("service-bridge".into())
            .stack_size(256 * 1024)
            .spawn(move || {
                // SAFETY: the JNI caller transferred this descriptor and closes it only on failure.
                let owned = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
                m.bridge_service(port as u16, owned);
            });
        match bridged {
            Ok(_) => 0,
            Err(_) => -1,
        }
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_ServiceJobNative_poll<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    pid: jint,
    stop: jboolean,
    output: JByteArray<'l>,
) -> jlong {
    guarded!("ServiceJobNative.poll", throws env, -1, {
        let mut buf = [0u8; 64 * 1024];
        let (Some(m), Ok(len)) = (machine(handle), env.get_array_length(&output)) else {
            return -1;
        };
        let len = (len as usize).min(buf.len());
        let Ok((count, terminal)) = m.poll_workspace_job(pid as u32, stop != 0, &mut buf[..len]) else {
            throw(&mut env, "Guest job supervision failed");
            return -1;
        };
        if count != 0 {
            // SAFETY: i8 and u8 have the same layout and the returned count fits buf.
            let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<i8>(), count) };
            if env.set_byte_array_region(&output, 0, bytes).is_err() {
                return -1;
            }
        }
        let result = terminal.map_or(0, |(exit, stopped)| {
            let code = match exit {
                ExitStatus::Exited(code) => code,
                ExitStatus::Signaled { signal, .. } => -signal.number(),
            };
            ((if stopped { 2 } else { 1 }) << 48) | ((code as u16 as jlong) << 32)
        });
        result | count as jlong
    })
}
