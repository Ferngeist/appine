use super::*;

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_WorkspaceJobNative_spawn<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    argv: JObjectArray<'l>,
    cwd: JString<'l>,
) -> jint {
    guarded!("WorkspaceJobNative.spawn", throws env, -1, {
        let (Some(m), Some(argv), Some(cwd)) = (
            machine(handle),
            strings(&mut env, &argv),
            string(&mut env, &cwd),
        ) else {
            return -1;
        };
        // A rejected launch has no guest job; do not return host filesystem diagnostics.
        match m.spawn_workspace_job(argv, cwd.as_bytes()) {
            Ok(pid) => pid as jint,
            Err(appine_kernel::RunError::Internal) => {
                throw(&mut env, "Guest job supervisor failed during launch");
                -1
            }
            Err(_) => -1,
        }
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_WorkspaceJobNative_poll<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    pid: jint,
    stop: jboolean,
    output: JByteArray<'l>,
) -> jlong {
    guarded!("WorkspaceJobNative.poll", throws env, -1, {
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
