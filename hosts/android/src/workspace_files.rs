use std::fs::File;
use std::path::Path;

use appine_kernel::vfs::broker;
use jni::objects::{JByteArray, JClass, JString};
use jni::sys::{jbyteArray, jint};
use jni::JNIEnv;

use super::{duplicate_fd, string, throw};

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_WorkspaceNative_serveFiles<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    store: JString<'l>,
    guest: jint,
    host: jint,
    lifetime: jint,
) {
    guarded!("WorkspaceNative.serveFiles", throws env, (), {
        let Some(store) = string(&mut env, &store) else { return };
        let result = (|| -> Result<(), Box<dyn std::error::Error>> {
            broker::serve_workspace(
                Path::new(&store), duplicate_fd(guest)?.into(), duplicate_fd(host)?.into(),
                duplicate_fd(lifetime)?.into(),
            ).map_err(|e| std::io::Error::from_raw_os_error(e.0))?;
            Ok(())
        })();
        if result.is_err() { throw(&mut env, "Workspace storage unavailable".to_owned()); }
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_WorkspaceNative_relayFile<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    socket: jint,
    request: JByteArray<'l>,
    staged: jint,
) -> jbyteArray {
    guarded!("WorkspaceNative.relayFile", throws env, std::ptr::null_mut(), {
        command(&mut env, &request, staged, |bytes, stage| {
            Ok(broker::relay_workspace_file(duplicate_fd(socket)?.into(), bytes, stage)?)
        })
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_WorkspaceNative_idleFile<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    store: JString<'l>,
    request: JByteArray<'l>,
    staged: jint,
) -> jbyteArray {
    guarded!("WorkspaceNative.idleFile", throws env, std::ptr::null_mut(), {
        let Some(store) = string(&mut env, &store) else { return std::ptr::null_mut() };
        command(&mut env, &request, staged, |bytes, stage| {
            Ok(broker::idle_workspace_file(Path::new(&store), bytes, stage)
                .map_err(|e| std::io::Error::from_raw_os_error(e.0))?)
        })
    })
}

fn command<'l>(
    env: &mut JNIEnv<'l>,
    request: &JByteArray<'l>,
    staged: jint,
    run: impl FnOnce(&[u8], Option<&File>) -> Result<Vec<u8>, Box<dyn std::error::Error>>,
) -> jbyteArray {
    let result = (|| -> Result<jbyteArray, Box<dyn std::error::Error>> {
        let bytes = env.convert_byte_array(request)?;
        let stage = (staged >= 0)
            .then(|| duplicate_fd(staged).map(File::from))
            .transpose()?;
        Ok(env
            .byte_array_from_slice(&run(&bytes, stage.as_ref())?)?
            .into_raw())
    })();
    match result {
        Ok(value) => value,
        Err(_) => {
            throw(env, "Workspace storage unavailable".to_owned());
            std::ptr::null_mut()
        }
    }
}
