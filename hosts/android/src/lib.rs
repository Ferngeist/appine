//! Appine's Android native library (design doc §3, the android/native map): the Kotlin shell uses
//! the kernel layer through JNI.
//!
//! The matching Kotlin declarations are in
//! `native/kotlin/io/github/mthli/appine/Native*.kt` in Porthole.
//! [`Machine`]s are registered in a table, and Kotlin gets a number (a `long` handle). Each call
//! takes a temporary reference, so `stop` is safe even concurrently with a read blocked on another
//! thread: the Machine is dropped only when the last reference goes away. `stop` removes it from
//! the table, and later calls with the handle (such as `closeConsole`, cleaned up only after the
//! session ends) do not find it and treat the console as closed.
//! Errors throw `java.io.IOException`. Blocking calls (reading a console, waiting for a process to
//! end) are made by Kotlin on background threads. Kernel-layer bugs (panics) are meant to be caught
//! inside the [`Machine`] methods and become errors of these calls, so that they do not cross the
//! JNI boundary and abort the app process. Only the methods that wrap their work in the kernel's
//! `host_call` do so; a panic in an unwrapped one (such as [`Machine::wait`] or the wait loops of
//! console reads) or in this crate's own code is caught by every JNI function ([`guarded`]) and
//! fails that call instead.
//!
//! Compiled only for Android; on other hosts it is an empty library.
#![cfg(target_os = "android")]

use std::collections::BTreeMap;
use std::ffi::CString;
use std::os::fd::FromRawFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, Once, PoisonError};

use appine_kernel::errno::Errno;
use appine_kernel::vfs::browse;
use appine_kernel::vfs::store::Store;
use appine_kernel::{
    BackupValidationError, ExitStatus, HostRoute, Machine, MachineOptions, Power, Stdio, Tier,
};
use jni::JNIEnv;
use jni::objects::{JByteArray, JClass, JLongArray, JObject, JObjectArray, JString};
use jni::sys::{
    jboolean, jbooleanArray, jbyteArray, jint, jlong, jlongArray, jobject, jobjectArray, jstring,
};

/// Runs the body of a JNI function. A panic in it (a kernel-layer bug outside the calls the kernel
/// wraps itself, or one in this crate) would unwind out of `extern "system"` and abort the app
/// with every session in it; it is caught instead, logged to logcat after the panic message the
/// panic hook writes to stderr, and the call returns `fallback`, which Kotlin takes as a failure of
/// that call: an `IOException` with `throws env` (the functions Kotlin declares `@Throws`), an
/// ended console or process, or an empty answer.
macro_rules! guarded {
    ($function:literal, $fallback:expr, $body:block) => {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || $body)) {
            Ok(r) => r,
            Err(_) => {
                crate::panicked($function, None);
                $fallback
            }
        }
    };
    ($function:literal, throws $env:ident, $fallback:expr, $body:block) => {{
        let raw = $env.get_raw();
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || $body)) {
            Ok(r) => r,
            Err(_) => {
                crate::panicked($function, Some(raw));
                $fallback
            }
        }
    }};
}

mod service_job;
mod workspace_files;
mod workspace_job;

/// A JNI function's body panicked ([`guarded`]): logs it, and when Kotlin expects an exception
/// from the call, throws one unless one is already pending.
fn panicked(function: &str, env: Option<*mut jni::sys::JNIEnv>) {
    eprintln!("appine: internal error in {function} (a panic, logged above); the call failed");
    // SAFETY: the pointer is the JNIEnv this call was made with, on this thread
    if let Some(Ok(mut env)) = env.map(|raw| unsafe { JNIEnv::from_raw(raw) })
        && !env.exception_check().unwrap_or(true)
    {
        throw(&mut env, format!("internal error in {function}"));
    }
}

/// Called before any other function: stderr goes to logcat, and with `verbose` the kernel layer's
/// debug log is turned on.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_NativeLibrary_init<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    verbose: jboolean,
) {
    guarded!("NativeLibrary.init", (), {
        redirect_stderr();
        if verbose != 0 {
            // SAFETY: set before the kernel layer is used; no other thread reads the environment yet
            unsafe { std::env::set_var("APPINE_LOG", "1") };
        }
    })
}

/// Sends stderr (kernel-layer logs, internal errors) to logcat.
fn redirect_stderr() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        #[link(name = "log")]
        unsafe extern "C" {
            fn __android_log_write(
                prio: i32,
                tag: *const libc::c_char,
                text: *const libc::c_char,
            ) -> i32;
        }
        const ANDROID_LOG_INFO: i32 = 4;
        let mut fds = [0; 2];
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return;
        }
        let [read_end, write_end] = fds;
        // Spawn the reader before redirecting fd 2 so a spawn failure never leaves stderr pointing
        // at an unread pipe; write_end stays open across spawn so the reader cannot see EOF early.
        let spawned = std::thread::Builder::new()
            .name("stderr-log".into())
            .spawn(move || {
                use std::io::{BufRead, BufReader};
                use std::os::fd::FromRawFd;
                let input = unsafe { std::fs::File::from_raw_fd(read_end) };
                let tag = c"appine";
                for line in BufReader::new(input).split(b'\n').map_while(Result::ok) {
                    if let Ok(text) = CString::new(line) {
                        unsafe {
                            __android_log_write(ANDROID_LOG_INFO, tag.as_ptr(), text.as_ptr())
                        };
                    }
                }
            });
        if spawned.is_err() {
            unsafe {
                libc::close(read_end);
                libc::close(write_end);
            }
            return;
        }
        if unsafe { libc::dup2(write_end, 2) } < 0 {
            // Closing write_end delivers EOF to stderr-log so it exits cleanly.
            unsafe { libc::close(write_end) };
            return;
        }
        if write_end != 2 {
            unsafe { libc::close(write_end) };
        }
    });
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_NativeStore_importRootfs<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    store: JString<'l>,
    tarball: JString<'l>,
) {
    guarded!("NativeStore.importRootfs", throws env, (), {
        let (Some(store), Some(tarball)) = (string(&mut env, &store), string(&mut env, &tarball))
        else {
            return;
        };
        if let Err(e) = appine_kernel::import_rootfs(store.as_ref(), tarball.as_ref()) {
            throw(&mut env, format!("cannot import the rootfs: {e}"));
        }
    })
}

/// Writes the store to disk (after an import and writing the configuration, before renaming it into
/// place).
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_NativeStore_syncRootfs<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    store: JString<'l>,
) {
    guarded!("NativeStore.syncRootfs", throws env, (), {
        let Some(store) = string(&mut env, &store) else {
            return;
        };
        if let Err(e) = appine_kernel::sync_store(store.as_ref()) {
            throw(&mut env, format!("cannot sync the rootfs: {e}"));
        }
    })
}

/// Allocates a cancel flag handle for backup export/import operations.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_Native_newCancelFlag<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
) -> jlong {
    guarded!("Native.newCancelFlag", 0, {
        let id = NEXT_CANCEL_FLAG.fetch_add(1, Ordering::Relaxed);
        cancel_flags().insert(id, Arc::new(AtomicBool::new(false)));
        id
    })
}

/// Signals an allocated cancel flag; safe to call from any thread or after [`freeCancelFlag`].
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_Native_cancelFlag<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    flag: jlong,
) {
    guarded!("Native.cancelFlag", (), {
        if let Some(cancel) = cancel_flags().get(&flag) {
            cancel.store(true, Ordering::Relaxed);
        }
    })
}

/// Releases a cancel flag handle from the handle table. Any in-flight backup operation retains its
/// cloned `Arc<AtomicBool>` until it returns.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_Native_freeCancelFlag<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    flag: jlong,
) {
    guarded!("Native.freeCancelFlag", (), {
        cancel_flags().remove(&flag);
    })
}

/// Streams a stopped store as a PAX `.tar.gz` archive to a duplicated copy of `fd`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_Native_exportRootfs<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    store: JString<'l>,
    fd: jint,
    cancel: jlong,
    on_progress: JObject<'l>,
) {
    guarded!("Native.exportRootfs", throws env, (), {
        let Some(store) = string(&mut env, &store) else {
            return;
        };
        let Some(file) = dup_fd_as_file(&mut env, fd, "export") else {
            return;
        };
        let cancel_flag = lookup_cancel_flag(cancel);
        let writer = std::io::BufWriter::with_capacity(64 * 1024, file);
        let result = appine_kernel::export_rootfs(
            store.as_ref(),
            writer,
            &cancel_flag,
            |done, total, bytes| {
                notify_backup_progress(&mut env, &on_progress, done, total, bytes);
            },
        );
        if let Err(e) = result {
            throw_backup_io_error(&mut env, "export", e);
        }
    })
}

/// Creates a new store at `store` and imports a `.tar.gz` archive from a duplicated copy of `fd`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_Native_importRootfsFd<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    store: JString<'l>,
    fd: jint,
    cancel: jlong,
    on_progress: JObject<'l>,
) {
    guarded!("Native.importRootfsFd", throws env, (), {
        let Some(store) = string(&mut env, &store) else {
            return;
        };
        let Some(file) = dup_fd_as_file(&mut env, fd, "import") else {
            return;
        };
        let cancel_flag = lookup_cancel_flag(cancel);
        let result =
            appine_kernel::import_rootfs_reader(store.as_ref(), file, &cancel_flag, |bytes| {
                notify_backup_progress(&mut env, &on_progress, bytes, 0, bytes);
            });
        if let Err(e) = result {
            throw_backup_io_error(&mut env, "import", e);
        }
    })
}

/// Validates an imported backup store and returns `"alpine"` or `"debian"`, throwing a typed
/// `IOException` message on rejection.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_Native_validateBackupStore<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    store: JString<'l>,
) -> jstring {
    guarded!("Native.validateBackupStore", throws env, std::ptr::null_mut(), {
        let Some(store) = string(&mut env, &store) else {
            return std::ptr::null_mut();
        };
        match appine_kernel::validate_backup_store(store.as_ref()) {
            Ok(distro) => env
                .new_string(distro.as_str())
                .map(JString::into_raw)
                .unwrap_or(std::ptr::null_mut()),
            Err(err) => {
                let message = match err {
                    BackupValidationError::UnsupportedDistro => {
                        "backup:unsupported_distro".to_owned()
                    }
                    BackupValidationError::WrongArchitecture => {
                        "backup:wrong_architecture".to_owned()
                    }
                    BackupValidationError::InvalidArchive => "backup:invalid_archive".to_owned(),
                    BackupValidationError::Io(e) => format!("cannot validate backup: {e}"),
                };
                throw(&mut env, message);
                std::ptr::null_mut()
            }
        }
    })
}

/// Opens the store once without a background reaper thread and passes a thread-local session
/// handle to `action` (`LongConsumer.accept(long)`).
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_Native_withStore<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    store: JString<'l>,
    action: JObject<'l>,
) {
    guarded!("Native.withStore", throws env, (), {
        let Some(store) = string(&mut env, &store) else {
            return;
        };
        let r = appine_kernel::with_store(store.as_ref(), |s| {
            let guard = StoreSessionGuard::new(s);
            env.call_method(&action, "accept", "(J)V", &[guard.id.into()])
                .map(drop)
                .map_err(|_| Errno::EIO)
        });
        if let Err(e) = r
            && !env.exception_check().unwrap_or(true)
        {
            throw(&mut env, format!("cannot open {store}: {e}"));
        }
    })
}

/// Writes a file on an active [`Java_io_github_mthli_appine_Native_withStore`] session.
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub extern "system" fn Java_io_github_mthli_appine_Native_storeWriteFile<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    session: jlong,
    path: JString<'l>,
    data: JByteArray<'l>,
    mode: jint,
    overwrite: jboolean,
    uid: jint,
    gid: jint,
) {
    guarded!("Native.storeWriteFile", throws env, (), {
        let Some(path) = string(&mut env, &path) else {
            return;
        };
        let Ok(data) = env.convert_byte_array(&data) else {
            return;
        };
        let (Ok(uid), Ok(gid)) = (u32::try_from(uid), u32::try_from(gid)) else {
            throw(&mut env, format!("cannot write {path}: invalid uid/gid"));
            return;
        };
        let r = with_store_session(session, |s| {
            appine_kernel::write_file_in(
                s,
                &path,
                &data,
                mode as u32,
                overwrite != 0,
                uid,
                gid,
            )
        });
        if let Err(e) = r {
            throw(&mut env, format!("cannot write {path}: {e}"));
        }
    })
}

/// Reads a regular file on an active [`Java_io_github_mthli_appine_Native_withStore`] session.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_Native_storeReadFile<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    session: jlong,
    path: JString<'l>,
) -> jbyteArray {
    guarded!("Native.storeReadFile", throws env, std::ptr::null_mut(), {
        let Some(path) = string(&mut env, &path) else {
            return std::ptr::null_mut();
        };
        let r = with_store_session(session, |s| appine_kernel::read_file_in(s, &path));
        read_file_result(&mut env, &path, r)
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_NativeStore_writeFile<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    store: JString<'l>,
    path: JString<'l>,
    data: JByteArray<'l>,
    mode: jint,
    overwrite: jboolean,
) {
    guarded!("NativeStore.writeFile", throws env, (), {
        let (Some(store), Some(path)) = (string(&mut env, &store), string(&mut env, &path)) else {
            return;
        };
        let Ok(data) = env.convert_byte_array(&data) else {
            return;
        };
        let r = appine_kernel::write_file(
            store.as_ref(),
            &path,
            &data,
            mode as u32,
            overwrite != 0,
            // NativeStore.kt passes no owner: new files belong to root, as before
            0,
            0,
        );
        if let Err(e) = r {
            throw(&mut env, format!("cannot write {path}: {e}"));
        }
    })
}

/// Reads a regular file in the store (for the host to look at configuration files, such as listing
/// accounts in Settings): returns null when it does not exist and throws IOException for other
/// errors. Also works while the kernel runs: when the store is opened separately, the kernel's
/// deferred write transaction commits first.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_NativeStore_readFile<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    store: JString<'l>,
    path: JString<'l>,
) -> jbyteArray {
    guarded!("NativeStore.readFile", throws env, std::ptr::null_mut(), {
        let (Some(store), Some(path)) = (string(&mut env, &store), string(&mut env, &path)) else {
            return std::ptr::null_mut();
        };
        let r = appine_kernel::read_file(store.as_ref(), &path);
        read_file_result(&mut env, &path, r)
    })
}

fn read_file_result(
    env: &mut JNIEnv<'_>,
    path: &str,
    result: Result<Vec<u8>, Errno>,
) -> jbyteArray {
    match result {
        Ok(data) => env
            .byte_array_from_slice(&data)
            .map(JByteArray::into_raw)
            .unwrap_or(std::ptr::null_mut()),
        Err(Errno::ENOENT) => std::ptr::null_mut(),
        Err(e) => {
            throw(env, format!("cannot read {path}: {e}"));
            std::ptr::null_mut()
        }
    }
}

/// Active stack-scoped [`Store`] session bound to the opening thread for the duration of
/// [`Java_io_github_mthli_appine_Native_withStore`].
struct ActiveStoreSession {
    store: *const Store,
    in_use: bool,
}

static NEXT_STORE_SESSION: AtomicI64 = AtomicI64::new(1);

thread_local! {
    #[allow(clippy::missing_const_for_thread_local)] // already const; Android clippy misfires
    static STORE_SESSIONS: std::cell::RefCell<BTreeMap<jlong, ActiveStoreSession>> =
        const { std::cell::RefCell::new(BTreeMap::new()) };
}

struct StoreSessionGuard {
    id: jlong,
}

impl StoreSessionGuard {
    fn new(store: &Store) -> Self {
        let id = NEXT_STORE_SESSION.fetch_add(1, Ordering::Relaxed);
        STORE_SESSIONS.with(|sessions| {
            sessions.borrow_mut().insert(
                id,
                ActiveStoreSession {
                    store: std::ptr::from_ref(store),
                    in_use: false,
                },
            );
        });
        Self { id }
    }
}

impl Drop for StoreSessionGuard {
    fn drop(&mut self) {
        STORE_SESSIONS.with(|sessions| {
            sessions.borrow_mut().remove(&self.id);
        });
    }
}

fn with_store_session<R>(
    handle: jlong,
    f: impl FnOnce(&Store) -> Result<R, Errno>,
) -> Result<R, Errno> {
    let ptr = STORE_SESSIONS.with(|sessions| {
        let mut map = sessions.borrow_mut();
        let entry = map.get_mut(&handle)?;
        if entry.in_use {
            return None;
        }
        entry.in_use = true;
        Some(entry.store)
    });
    let Some(ptr) = ptr else {
        return Err(Errno::EBADF);
    };
    struct BusyGuard(jlong);
    impl Drop for BusyGuard {
        fn drop(&mut self) {
            STORE_SESSIONS.with(|sessions| {
                if let Some(entry) = sessions.borrow_mut().get_mut(&self.0) {
                    entry.in_use = false;
                }
            });
        }
    }
    let _busy = BusyGuard(handle);
    // SAFETY: `StoreSessionGuard` removes `handle` from this thread's map before the `Store` on
    // `Native_withStore`'s stack is dropped, `STORE_SESSIONS` is thread-local so no other thread
    // can observe `ptr`, and `in_use` prevents re-entrant access on the same handle.
    f(unsafe { &*ptr })
}

// ---- The host browsing the store (DocumentsProvider, the android/documents map) ----
//
// On the Java side paths are strings (document IDs): guest file names are arbitrary bytes; the
// valid UTF-8 parts stay as they are, while `%`, control characters (each line of a list is
// separated by tabs) and bytes that are not UTF-8 are written as `%XX`, so they convert back
// exactly.
// Each entry is `<type d|f>\t<bytes>\t<modification time (ms)>\t<permission bits>`; list and search
// results are also prefixed with the name or path and a tab. Errors map by errno to `IOException`
// subclasses: `ENOENT`/`ENOTDIR` throw `FileNotFoundException`, `EEXIST` throws
// `FileAlreadyExistsException`, `EACCES` throws `AccessDeniedException`, and all other errnos
// throw `IOException`.

/// The most entries (directory entries) one search looks at: it does not search forever in a big
/// tree like /usr.
const SEARCH_BUDGET: usize = 50_000;

/// The directory or regular file a path (document ID) points at (following symbolic links).
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_NativeBrowse_browseStat<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    store: JString<'l>,
    path: JString<'l>,
) -> jstring {
    guarded!("NativeBrowse.browseStat", throws env, std::ptr::null_mut(), {
        let (Some(store), Some(path)) = (string(&mut env, &store), string(&mut env, &path)) else {
            return std::ptr::null_mut();
        };
        let r = appine_kernel::browse(store.as_ref(), |s| {
            browse::stat(s, &browse::decode_path(&path))
        });
        match r {
            Ok(st) => env
                .new_string(stat_fields(&st))
                .map(|s| s.into_raw())
                .unwrap_or(std::ptr::null_mut()),
            Err(e) => {
                browse_error(&mut env, "find", &path, e);
                std::ptr::null_mut()
            }
        }
    })
}

/// Lists a directory: each entry is `<name>\t<type>\t…`, with the name written by
/// [`browse::encode_path`].
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_NativeBrowse_browseList<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    store: JString<'l>,
    dir: JString<'l>,
) -> jobjectArray {
    guarded!("NativeBrowse.browseList", throws env, std::ptr::null_mut(), {
        let (Some(store), Some(dir)) = (string(&mut env, &store), string(&mut env, &dir)) else {
            return std::ptr::null_mut();
        };
        let r = appine_kernel::browse(store.as_ref(), |s| {
            browse::list(s, &browse::decode_path(&dir))
        });
        match r {
            Ok(entries) => {
                let lines: Vec<String> = entries
                    .iter()
                    .map(|e| format!("{}\t{}", browse::encode_path(&e.name), stat_fields(&e.stat)))
                    .collect();
                string_array(&mut env, &lines)
            }
            Err(e) => {
                browse_error(&mut env, "list", &dir, e);
                std::ptr::null_mut()
            }
        }
    })
}

/// Current SAF document generations in one read snapshot, including symlink traversal.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_Native_browseGenerations<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    store: JString<'l>,
    paths: JObjectArray<'l>,
) -> jlongArray {
    guarded!("Native.browseGenerations", throws env, std::ptr::null_mut(), {
        let (Some(store), Some(paths)) = (string(&mut env, &store), strings(&mut env, &paths)) else {
            return std::ptr::null_mut();
        };
        let paths: Vec<_> = paths.iter()
            .map(|p| browse::decode_path(&String::from_utf8_lossy(p)))
            .collect();
        let result = appine_kernel::browse(store.as_ref(), |s| browse::document_generations(s, &paths));
        let generations = match result {
            Ok(g) => g.into_iter().map(|n| n as i64).collect::<Vec<_>>(),
            Err(e) => {
                browse_error(&mut env, "lookup document generations in", &store, e);
                return std::ptr::null_mut();
            }
        };
        long_array(&env, &generations)
    })
}

/// Opens a regular file for reading and returns the host fd (handed to
/// ParcelFileDescriptor.adoptFd, which closes it).
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_NativeBrowse_browseOpen<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    store: JString<'l>,
    path: JString<'l>,
) -> jint {
    guarded!("NativeBrowse.browseOpen", throws env, -1, {
        use std::os::fd::IntoRawFd;
        let (Some(store), Some(path)) = (string(&mut env, &store), string(&mut env, &path)) else {
            return -1;
        };
        let r = appine_kernel::browse(store.as_ref(), |s| {
            browse::open(s, &browse::decode_path(&path))
        });
        match r {
            Ok(file) => file.into_raw_fd(),
            Err(e) => {
                browse_error(&mut env, "open", &path, e);
                -1
            }
        }
    })
}

/// Whether the regular files at these paths look like text ([`browse::looks_like_text`]), all
/// checked with one opening of the store. Only the first 1000 are looked at; the rest count as not
/// text.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_NativeBrowse_browseSniff<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    store: JString<'l>,
    paths: JObjectArray<'l>,
) -> jbooleanArray {
    guarded!("NativeBrowse.browseSniff", throws env, std::ptr::null_mut(), {
        /// The most files looked at in one call: each has to be opened on the host and 4 KB read, so a
        /// big directory cannot go on forever.
        const SNIFF_MAX: usize = 1000;
        let (Some(store), Some(paths)) = (string(&mut env, &store), strings(&mut env, &paths)) else {
            return std::ptr::null_mut();
        };
        let r = appine_kernel::browse(store.as_ref(), |s| {
            Ok(paths
                .iter()
                .enumerate()
                .map(|(i, p)| {
                    let p = browse::decode_path(&String::from_utf8_lossy(p));
                    jboolean::from(i < SNIFF_MAX && browse::looks_like_text(s, &p))
                })
                .collect::<Vec<jboolean>>())
        });
        let texts = match r {
            Ok(t) => t,
            Err(e) => {
                browse_error(&mut env, "open", &store, e);
                return std::ptr::null_mut();
            }
        };
        let Ok(array) = env.new_boolean_array(texts.len() as jint) else {
            return std::ptr::null_mut();
        };
        if env.set_boolean_array_region(&array, 0, &texts).is_err() {
            return std::ptr::null_mut();
        }
        array.into_raw()
    })
}

/// Searches by name under a directory (case-insensitive): each entry is `<path>\t<type>\t…`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_NativeBrowse_browseSearch<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    store: JString<'l>,
    dir: JString<'l>,
    query: JString<'l>,
    limit: jint,
) -> jobjectArray {
    guarded!("NativeBrowse.browseSearch", throws env, std::ptr::null_mut(), {
        let (Some(store), Some(dir), Some(query)) = (
            string(&mut env, &store),
            string(&mut env, &dir),
            string(&mut env, &query),
        ) else {
            return std::ptr::null_mut();
        };
        let r = appine_kernel::browse(store.as_ref(), |s| {
            browse::search(
                s,
                &browse::decode_path(&dir),
                &query,
                limit.max(0) as usize,
                SEARCH_BUDGET,
            )
        });
        match r {
            Ok(found) => {
                let lines: Vec<String> = found
                    .iter()
                    .map(|(p, st)| format!("{}\t{}", browse::encode_path(p), stat_fields(st)))
                    .collect();
                string_array(&mut env, &lines)
            }
            Err(e) => {
                browse_error(&mut env, "search", &dir, e);
                std::ptr::null_mut()
            }
        }
    })
}

// Changes: all confined to `top` (the login account's home directory), judged by real path (see
// [`browse`]). New names come from the user and are used as UTF-8 as they are, without decoding
// `%XX`; returned names are written by [`browse::encode_path`].

/// Calls the writer with a borrowed staging fd, then publishes the complete file in the home.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_Native_browseImport<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    store: JString<'l>,
    home: JString<'l>,
    name: JString<'l>,
    uid: jint,
    gid: jint,
    writer: JObject<'l>,
) -> jstring {
    use appine_kernel::errno::Errno;
    use std::os::fd::AsRawFd;

    guarded!("Native.browseImport", throws env, std::ptr::null_mut(), {
        let (Some(store), Some(home), Some(name)) = (
            string(&mut env, &store),
            string(&mut env, &home),
            string(&mut env, &name),
        ) else {
            return std::ptr::null_mut();
        };
        let (Ok(uid), Ok(gid)) = (u32::try_from(uid), u32::try_from(gid)) else {
            browse_error(&mut env, &format!("import {name} into"), &home, Errno::EINVAL);
            return std::ptr::null_mut();
        };
        let r = appine_kernel::browse_changing(store.as_ref(), |s, changes| {
            browse::import_file(
                s,
                &browse::decode_path(&home),
                name.as_bytes(),
                (uid, gid),
                |file| {
                    env.call_method(&writer, "accept", "(I)V", &[file.as_raw_fd().into()])
                        .map(drop)
                        .map_err(|_| Errno::EIO)
                },
                changes,
            )
        });
        match r {
            Ok(name) => env
                .new_string(browse::encode_path(&name))
                .map(|s| s.into_raw())
                .unwrap_or(std::ptr::null_mut()),
            Err(e) => {
                if !env.exception_check().unwrap_or(true) {
                    browse_error(&mut env, &format!("import {name} into"), &home, e);
                }
                std::ptr::null_mut()
            }
        }
    })
}

/// Creates a file or directory ([directory]) in directory [dir], owned by [uid] and [gid]; when the
/// name is taken another one is used, and the name actually used is returned.
#[unsafe(no_mangle)]
#[allow(clippy::too_many_arguments)]
pub extern "system" fn Java_io_github_mthli_appine_NativeBrowse_browseCreate<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    store: JString<'l>,
    top: JString<'l>,
    dir: JString<'l>,
    name: JString<'l>,
    directory: jboolean,
    uid: jint,
    gid: jint,
) -> jstring {
    guarded!("NativeBrowse.browseCreate", throws env, std::ptr::null_mut(), {
        let (Some(store), Some(top), Some(dir), Some(name)) = (
            string(&mut env, &store),
            string(&mut env, &top),
            string(&mut env, &dir),
            string(&mut env, &name),
        ) else {
            return std::ptr::null_mut();
        };
        let (Ok(uid), Ok(gid)) = (u32::try_from(uid), u32::try_from(gid)) else {
            browse_error(&mut env, "create in", &dir, Errno::EINVAL);
            return std::ptr::null_mut();
        };
        let r = appine_kernel::browse_changing(store.as_ref(), |s, changes| {
            browse::create(
                s,
                &browse::decode_path(&top),
                &browse::decode_path(&dir),
                name.as_bytes(),
                directory != 0,
                (uid, gid),
                changes,
            )
        });
        match r {
            Ok(name) => env
                .new_string(browse::encode_path(&name))
                .map(|s| s.into_raw())
                .unwrap_or(std::ptr::null_mut()),
            Err(e) => {
                browse_error(&mut env, "create in", &dir, e);
                std::ptr::null_mut()
            }
        }
    })
}

/// Removes a file, a symbolic link or a whole directory tree.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_NativeBrowse_browseRemove<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    store: JString<'l>,
    top: JString<'l>,
    path: JString<'l>,
) {
    guarded!("NativeBrowse.browseRemove", throws env, (), {
        let (Some(store), Some(top), Some(path)) = (
            string(&mut env, &store),
            string(&mut env, &top),
            string(&mut env, &path),
        ) else {
            return;
        };
        let r = appine_kernel::browse_changing(store.as_ref(), |s, changes| {
            browse::remove(
                s,
                &browse::decode_path(&top),
                &browse::decode_path(&path),
                changes,
            )
        });
        if let Err(e) = r {
            browse_error(&mut env, "delete", &path, e);
        }
    })
}

/// Renames within the same directory ([name] is the new name), without replacing.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_NativeBrowse_browseRename<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    store: JString<'l>,
    top: JString<'l>,
    path: JString<'l>,
    name: JString<'l>,
) -> jstring {
    guarded!("NativeBrowse.browseRename", throws env, std::ptr::null_mut(), {
        let (Some(store), Some(top), Some(path), Some(name)) = (
            string(&mut env, &store),
            string(&mut env, &top),
            string(&mut env, &path),
            string(&mut env, &name),
        ) else {
            return std::ptr::null_mut();
        };
        let r = appine_kernel::browse_changing(store.as_ref(), |s, changes| {
            browse::rename(
                s,
                &browse::decode_path(&top),
                &browse::decode_path(&path),
                name.as_bytes(),
                changes,
            )
        });
        match r {
            Ok(()) => env
                .new_string(browse::encode_path(name.as_bytes()))
                .map(|s| s.into_raw())
                .unwrap_or(std::ptr::null_mut()),
            Err(e) => {
                browse_error(&mut env, "rename", &path, e);
                std::ptr::null_mut()
            }
        }
    })
}

/// Moves to another directory [to], keeping the name, without replacing.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_NativeBrowse_browseMove<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    store: JString<'l>,
    top: JString<'l>,
    path: JString<'l>,
    to: JString<'l>,
) {
    guarded!("NativeBrowse.browseMove", throws env, (), {
        let (Some(store), Some(top), Some(path), Some(to)) = (
            string(&mut env, &store),
            string(&mut env, &top),
            string(&mut env, &path),
            string(&mut env, &to),
        ) else {
            return;
        };
        let r = appine_kernel::browse_changing(store.as_ref(), |s, changes| {
            browse::move_to(
                s,
                &browse::decode_path(&top),
                &browse::decode_path(&path),
                &browse::decode_path(&to),
                changes,
            )
        });
        if let Err(e) = r {
            browse_error(&mut env, "move", &path, e);
        }
    })
}

/// Opens a regular file for reading and writing (truncating first with [truncate], opening with
/// O_APPEND with [append]) and returns the host fd.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_NativeBrowse_browseOpenWrite<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    store: JString<'l>,
    top: JString<'l>,
    path: JString<'l>,
    truncate: jboolean,
    append: jboolean,
) -> jint {
    guarded!("NativeBrowse.browseOpenWrite", throws env, -1, {
        use std::os::fd::IntoRawFd;
        let (Some(store), Some(top), Some(path)) = (
            string(&mut env, &store),
            string(&mut env, &top),
            string(&mut env, &path),
        ) else {
            return -1;
        };
        let r = appine_kernel::browse_changing(store.as_ref(), |s, changes| {
            browse::open_write(
                s,
                &browse::decode_path(&top),
                &browse::decode_path(&path),
                truncate != 0,
                append != 0,
                changes,
            )
        });
        match r {
            Ok(file) => file.into_raw_fd(),
            Err(e) => {
                browse_error(&mut env, "open", &path, e);
                -1
            }
        }
    })
}

/// A file handed out by [browseOpenWrite] was closed: tells the running kernel it was written
/// (programs watching in the guest receive `IN_MODIFY` and `IN_CLOSE_WRITE`). No error if the file
/// disappeared meanwhile.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_NativeBrowse_browseWritten<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    store: JString<'l>,
    top: JString<'l>,
    path: JString<'l>,
) {
    guarded!("NativeBrowse.browseWritten", (), {
        let (Some(store), Some(top), Some(path)) = (
            string(&mut env, &store),
            string(&mut env, &top),
            string(&mut env, &path),
        ) else {
            return;
        };
        let _ = appine_kernel::browse_changing(store.as_ref(), |s, changes| {
            browse::written(
                s,
                &browse::decode_path(&top),
                &browse::decode_path(&path),
                changes,
            )
        });
    })
}

fn stat_fields(st: &appine_kernel::vfs::store::Stat) -> String {
    let kind = if st.is_dir() { 'd' } else { 'f' };
    let perm = st.mode & 0o7777;
    format!(
        "{kind}\t{}\t{}\t{perm}",
        st.size,
        st.mtime_ns.div_euclid(1_000_000)
    )
}

fn browse_error(env: &mut JNIEnv<'_>, what: &str, path: &str, e: appine_kernel::errno::Errno) {
    use appine_kernel::errno::Errno;
    let class = match e {
        Errno::ENOENT | Errno::ENOTDIR => "java/io/FileNotFoundException",
        Errno::EEXIST => "java/nio/file/FileAlreadyExistsException",
        Errno::EACCES => "java/nio/file/AccessDeniedException",
        _ => "java/io/IOException",
    };
    let _ = env.throw_new(class, format!("cannot {what} {path}: {e}"));
}

// ---- The kernel ----

/// Handle → Machine (module docs).
static MACHINES: Mutex<BTreeMap<jlong, Arc<Machine>>> = Mutex::new(BTreeMap::new());
static NEXT_HANDLE: AtomicI64 = AtomicI64::new(1);

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_NativeMachine_start<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    store: JString<'l>,
    tier: jint,
) -> jlong {
    guarded!("NativeMachine.start", throws env, 0, {
        let Some(store) = string(&mut env, &store) else {
            return 0;
        };
        let options = MachineOptions {
            tier: if tier == 1 {
                Tier::Dbt
            } else {
                Tier::Interpreter
            },
            rootfs: Some(PathBuf::from(store)),
            memory_limit: None,
            low_port_offset: None,
            always_map_low_ports: false,
            // Guest crashes are reported in the kernel log, which the app's bug reports carry
            exception_trace: true,
        };
        match Machine::start(&options) {
            Ok(m) => {
                let handle = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed);
                machines().insert(handle, Arc::new(m));
                handle
            }
            Err(e) => {
                throw(&mut env, format!("cannot start: {e}"));
                0
            }
        }
    })
}

fn duplicate_fd(fd: jint) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;
    let dup = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if dup < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // The input is borrowed by JNI. Only the newly allocated descriptor is owned here.
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(dup) })
}

fn serve_workspace<'l>(mut env: JNIEnv<'l>, store: JString<'l>, fd: jint) {
    guarded!("workspace serve", throws env, (), {
        let Some(path) = string(&mut env, &store) else {
            return;
        };
        match duplicate_fd(fd) {
            Ok(fd) => {
                if let Err(error) = appine_kernel::vfs::broker::serve(
                    std::path::Path::new(&path),
                    fd.into(),
                ) {
                    throw(&mut env, format!("workspace store server: {error:?}"));
                }
            }
            Err(error) => throw(&mut env, error.to_string()),
        }
    })
}

fn relay_workspace<'l>(
    mut env: JNIEnv<'l>,
    socket: jint,
    request: JByteArray<'l>,
    fd: jint,
    reply_class: &str,
) -> jni::sys::jobject {
    use std::os::fd::{AsRawFd, IntoRawFd};

    guarded!("workspace relay", throws env, std::ptr::null_mut(), {
        let relay = || -> Result<JObject<'l>, Box<dyn std::error::Error>> {
            let request = env.convert_byte_array(request)?;
            let file = (fd >= 0).then(|| duplicate_fd(fd).map(std::fs::File::from)).transpose()?;
            let (reply, file) = appine_kernel::vfs::broker::relay(
                duplicate_fd(socket)?.into(),
                &request,
                file.as_ref(),
            )?;
            let bytes = JObject::from(env.byte_array_from_slice(&reply)?);
            let value = env.new_object(
                reply_class,
                "([BI)V",
                &[
                    jni::objects::JValue::Object(&bytes),
                    jni::objects::JValue::Int(file.as_ref().map_or(-1, AsRawFd::as_raw_fd)),
                ],
            )?;
            if let Some(file) = file {
                let _ = file.into_raw_fd();
            }
            Ok(value)
        };
        match relay() {
            Ok(value) => value.into_raw(),
            Err(error) => {
                throw(&mut env, error.to_string());
                std::ptr::null_mut()
            }
        }
    })
}

const WORKSPACE_REPLY: &str = "io/github/mthli/appine/WorkspaceNative$Reply";

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_WorkspaceNative_serve<'l>(
    env: JNIEnv<'l>,
    _: JClass<'l>,
    store: JString<'l>,
    fd: jint,
) {
    serve_workspace(env, store, fd);
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_WorkspaceNative_relay<'l>(
    env: JNIEnv<'l>,
    _: JClass<'l>,
    socket: jint,
    request: JByteArray<'l>,
    fd: jint,
) -> jni::sys::jobject {
    relay_workspace(env, socket, request, fd, WORKSPACE_REPLY)
}

#[cfg(feature = "test-hooks")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_WorkspaceProbeNative_serve<'l>(
    env: JNIEnv<'l>,
    _: JClass<'l>,
    store: JString<'l>,
    fd: jint,
) {
    serve_workspace(env, store, fd);
}

#[cfg(feature = "test-hooks")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_WorkspaceProbeNative_relay<'l>(
    env: JNIEnv<'l>,
    _: JClass<'l>,
    socket: jint,
    request: JByteArray<'l>,
    fd: jint,
) -> jni::sys::jobject {
    relay_workspace(
        env,
        socket,
        request,
        fd,
        "io/github/mthli/appine/WorkspaceProbeNative$Reply",
    )
}

fn workspace_store<'l>(
    env: &JNIEnv<'l>,
    transport: JObject<'l>,
    signature: &'static str,
) -> jni::errors::Result<appine_kernel::vfs::store::Store> {
    let vm = env.get_java_vm()?;
    let client = env.new_global_ref(transport)?;
    Ok(appine_kernel::vfs::store::Store::remote_with(
        move |data, file| {
            use std::os::fd::{AsRawFd, FromRawFd};
            let jni_error = |e: jni::errors::Error| std::io::Error::other(e.to_string());
            let mut env = vm.attach_current_thread().map_err(jni_error)?;
            let result = env.with_local_frame(8, |env| -> jni::errors::Result<_> {
                let request = JObject::from(env.byte_array_from_slice(data)?);
                let reply = env
                    .call_method(
                        client.as_obj(),
                        "exchange",
                        signature,
                        &[
                            jni::objects::JValue::Object(&request),
                            jni::objects::JValue::Int(file.map_or(-1, AsRawFd::as_raw_fd)),
                        ],
                    )?
                    .l()?;
                let fd = env.get_field(&reply, "fd", "I")?.i()?;
                // Java detaches the reply's descriptor; the Rust File owns it now.
                let file = (fd >= 0).then(|| unsafe { std::fs::File::from_raw_fd(fd) });
                let data = env.get_field(&reply, "data", "[B")?.l()?;
                Ok((env.convert_byte_array(JByteArray::from(data))?, file))
            });
            if env.exception_check().unwrap_or(false) {
                let _ = env.exception_clear();
            }
            result.map_err(jni_error)
        },
    ))
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_WorkspaceNative_start<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    transport: JObject<'l>,
    memory_limit: jlong,
    network: JObject<'l>,
) -> jlong {
    guarded!("WorkspaceNative.start", throws env, 0, {
        let start = || -> Result<Machine, Box<dyn std::error::Error>> {
            // Before any guest code runs, stop this worker from re-aiming host descriptors.
            appine_hal::worker_seccomp::install()
                .map_err(std::io::Error::from_raw_os_error)?;
            let store = workspace_store(&env, transport, "([BI)Lio/github/mthli/appine/WorkspaceNative$Reply;")?;
            // 0 or less keeps the kernel's default (half the physical memory).
            let limit = u64::try_from(memory_limit).ok().filter(|&limit| limit > 0);
            let machine = Machine::start_brokered(store, limit)?;
            // No network object: the guest's sockets stay private for good.
            if !network.is_null() {
                workspace_network(&env, &machine, network)?;
            }
            Ok(machine)
        };
        let started = start();
        register_workspace(&mut env, started)
    })
}

/// Lets the guest reach the internet through the host's `WorkspaceNative.Network`: its `dial`
/// returns a connected descriptor or a negated errno, its `dns` an answer or null. Both run on
/// kernel threads and fail closed (the host refuses while the workspace's network is off).
fn workspace_network(env: &JNIEnv<'_>, machine: &Machine, network: JObject<'_>) -> jni::errors::Result<()> {
    use std::os::fd::OwnedFd;
    let vm = Arc::new(env.get_java_vm()?);
    let network = env.new_global_ref(network)?;
    let (dns_vm, dns_network) = (vm.clone(), network.clone());
    let (close_vm, close_network) = (vm.clone(), network.clone());
    let (close_tx, close_rx) = std::sync::mpsc::channel::<u64>();
    let _ = std::thread::Builder::new()
        .name("workspace-broker-close".into())
        .spawn(move || {
            let Ok(mut env) = close_vm.attach_current_thread() else {
                return;
            };
            while let Ok(token) = close_rx.recv() {
                let result = env.with_local_frame(4, |env| -> jni::errors::Result<()> {
                    env.call_method(
                        close_network.as_obj(),
                        "closed",
                        "(J)V",
                        &[jni::objects::JValue::Long(token as i64)],
                    )?;
                    Ok(())
                });
                if env.exception_check().unwrap_or(false) {
                    let _ = env.exception_clear();
                }
                let _ = result;
            }
        });
    machine.set_brokered_close(move |token| {
        let _ = close_tx.send(token);
    });
    machine.set_brokered_dns(move |query| {
        let mut env = dns_vm.attach_current_thread().map_err(|_| libc::EIO)?;
        let result = env.with_local_frame(4, |env| -> jni::errors::Result<(i32, Option<Vec<u8>>)> {
            let request = JObject::from(env.byte_array_from_slice(query)?);
            let reply = env.call_method(
                dns_network.as_obj(),
                "dns",
                "([B)Lio/github/mthli/appine/WorkspaceNative$DnsReply;",
                &[jni::objects::JValue::Object(&request)],
            )?.l()?;
            if reply.is_null() {
                return Ok((libc::EHOSTUNREACH, None));
            }
            let errno = env.get_field(&reply, "errno", "I")?.i()?;
            if errno != 0 {
                return Ok((errno, None));
            }
            let answer = env.get_field(&reply, "answer", "[B")?.l()?;
            if answer.is_null() {
                return Ok((libc::EHOSTUNREACH, None));
            }
            Ok((0, Some(env.convert_byte_array(JByteArray::from(answer))?)))
        });
        if env.exception_check().unwrap_or(false) {
            let _ = env.exception_clear();
        }
        match result {
            Ok((0, Some(answer))) if answer.len() >= 12 => Ok(answer),
            Ok((errno, _)) if errno != 0 => Err(errno),
            _ => Err(libc::EHOSTUNREACH),
        }
    });
    machine.set_brokered_dial(move |ty, ip, port| {
        let mut env = vm.attach_current_thread().map_err(|_| libc::EIO)?;
        let octets = match ip {
            std::net::IpAddr::V4(ip) => ip.octets().to_vec(),
            std::net::IpAddr::V6(ip) => ip.octets().to_vec(),
        };
        let result = env.with_local_frame(8, |env| -> jni::errors::Result<(jint, jlong)> {
            let address = JObject::from(env.byte_array_from_slice(&octets)?);
            let reply = env
                .call_method(
                    network.as_obj(),
                    "dial",
                    "(I[BI)Lio/github/mthli/appine/WorkspaceNative$DialReply;",
                    &[
                        jni::objects::JValue::Int(ty),
                        jni::objects::JValue::Object(&address),
                        jni::objects::JValue::Int(i32::from(port)),
                    ],
                )?
                .l()?;
            if reply.is_null() {
                return Ok((i32::MIN, 0));
            }
            let fd = env.get_field(&reply, "fd", "I")?.i()?;
            let token = env.get_field(&reply, "token", "J")?.j()?;
            Ok((fd, token))
        });
        if env.exception_check().unwrap_or(false) {
            let _ = env.exception_clear();
        }
        match result {
            // Java detached the descriptor for Rust to own.
            Ok((fd, token)) if fd >= 0 => Ok((
                unsafe { OwnedFd::from_raw_fd(fd) },
                u64::try_from(token).unwrap_or(0),
            )),
            Ok((errno, _)) => Err(errno.checked_neg().filter(|&e| e > 0).unwrap_or(libc::EIO)),
            Err(_) => Err(libc::EIO),
        }
    });
    Ok(())
}

/// Network off for a brokered workspace ([`Machine::network_off`]): ends the sockets the guest
/// moved onto host descriptors.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_WorkspaceNative_networkOff<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
) {
    guarded!("WorkspaceNative.networkOff", (), {
        if let Some(m) = machine(handle) {
            m.network_off();
        }
    })
}

/// Test-only: proves the worker's seccomp filter denies re-aiming a handed-out TCP socket.
#[cfg(feature = "test-hooks")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_WorkspaceProbeNative_probeReaim<'l>(
    env: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
) -> jint {
    guarded!("WorkspaceProbeNative.probeReaim", throws env, -1, {
        machine(handle).map_or(-1, |m| m.probe_reaim())
    })
}

fn register_workspace(
    env: &mut JNIEnv<'_>,
    started: Result<Machine, Box<dyn std::error::Error>>,
) -> jlong {
    match started {
        Ok(machine) => {
            let handle = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed);
            machines().insert(handle, Arc::new(machine));
            handle
        }
        Err(error) => {
            throw(env, format!("cannot start brokered workspace: {error}"));
            0
        }
    }
}

#[cfg(feature = "test-hooks")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_WorkspaceProbeNative_start<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    transport: JObject<'l>,
    dns: JObject<'l>,
    https: JObject<'l>,
) -> jlong {
    guarded!("WorkspaceProbeNative.start", throws env, 0, {
        let start = || -> Result<Machine, Box<dyn std::error::Error>> {
            let store = workspace_store(&env, transport, "([BI)Lio/github/mthli/appine/WorkspaceProbeNative$Reply;")?;
            let machine = Machine::start_brokered(store, None)?;
            if !dns.is_null() {
                let vm = env.get_java_vm()?;
                let dns = env.new_global_ref(dns)?;
                machine.set_brokered_dns(move |query| {
                    let mut env = vm.attach_current_thread().map_err(|_| libc::EIO)?;
                    let result = env.with_local_frame(4, |env| -> jni::errors::Result<_> {
                        let request = JObject::from(env.byte_array_from_slice(query)?);
                        let answer = env.call_method(
                            dns.as_obj(), "query", "([B)[B",
                            &[jni::objects::JValue::Object(&request)],
                        )?.l()?;
                        env.convert_byte_array(JByteArray::from(answer))
                    });
                    if env.exception_check().unwrap_or(false) {
                        let _ = env.exception_clear();
                    }
                    result.ok().filter(|answer| answer.len() >= 12).ok_or(libc::EHOSTUNREACH)
                });
            }
            if !https.is_null() {
                let vm = env.get_java_vm()?;
                let https = env.new_global_ref(https)?;
                machine.set_brokered_dial(move |ty, ip, port| {
                    use std::os::fd::FromRawFd;
                    // The probe's host side only knows HTTPS streams.
                    if ty != libc::SOCK_STREAM || port != 443 {
                        return Err(libc::ENETUNREACH);
                    }
                    let mut env = vm.attach_current_thread().map_err(|_| libc::EIO)?;
                    let result = env.with_local_frame(4, |env| -> jni::errors::Result<_> {
                        let address = JObject::from(env.new_string(ip.to_string())?);
                        let reply = env.call_method(
                            https.as_obj(), "open", "(Ljava/lang/String;)[I",
                            &[jni::objects::JValue::Object(&address)],
                        )?.l()?;
                        if reply.is_null() {
                            return Ok(None);
                        }
                        let mut fds = [-1; 3];
                        env.get_int_array_region(jni::objects::JIntArray::from(reply), 0, &mut fds)?;
                        // Java detached these pipe descriptors for Rust to own.
                        Ok(Some(unsafe {
                            (std::fs::File::from_raw_fd(fds[0]), std::fs::File::from_raw_fd(fds[1]),
                             std::fs::File::from_raw_fd(fds[2]))
                        }))
                    });
                    if env.exception_check().unwrap_or(false) {
                        let _ = env.exception_clear();
                    }
                    let (input, output, cancel) = result.map_err(|_| libc::EIO)?.ok_or(libc::EACCES)?;
                    workspace_https_bridge(input, output, cancel)
                        .map(|fd| (fd, 0))
                        .map_err(|e| e.raw_os_error().unwrap_or(libc::EIO))
                });
            }
            Ok(machine)
        };
        let started = start();
        register_workspace(&mut env, started)
    })
}

#[cfg(feature = "test-hooks")]
fn workspace_https_bridge(
    mut input: std::fs::File,
    mut output: std::fs::File,
    cancel: std::fs::File,
) -> std::io::Result<std::os::fd::OwnedFd> {
    use std::io::{self, ErrorKind, Read, Write};
    use std::net::Shutdown;
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    let (guest, mut writer) = UnixStream::pair()?;
    guest.set_nonblocking(true)?;
    writer.set_nonblocking(true)?;
    for fd in [input.as_raw_fd(), output.as_raw_fd()] {
        if unsafe { libc::fcntl(fd, libc::F_SETFL, libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    let cancel = Arc::new(cancel);
    let send_cancel = cancel.clone();
    let mut reader = writer.try_clone()?;
    // Explicit read/write avoids Android cross-domain splice restrictions.
    fn relay(
        from: &mut (impl Read + AsRawFd),
        to: &mut (impl Write + AsRawFd),
        cancel: &std::fs::File,
    ) -> io::Result<()> {
        let mut stop = libc::pollfd {
            fd: cancel.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let mut wait = |fd, events| -> io::Result<bool> {
            let mut fds = [
                stop,
                libc::pollfd {
                    fd,
                    events,
                    revents: 0,
                },
            ];
            loop {
                if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } < 0 {
                    let error = io::Error::last_os_error();
                    if error.kind() == ErrorKind::Interrupted {
                        continue;
                    }
                    return Err(error);
                }
                if fds[0].revents & libc::POLLIN != 0 {
                    return Ok(false);
                }
                if fds[0].revents != 0 {
                    // No revoke byte: the host finished and buffered data can still drain.
                    stop.fd = -1;
                    fds[0].fd = -1;
                }
                if fds[1].revents != 0 {
                    return Ok(true);
                }
            }
        };
        let mut buffer = [0; 8192];
        while wait(from.as_raw_fd(), libc::POLLIN)? {
            match from.read(&mut buffer) {
                Ok(0) => return Ok(()),
                Ok(n) => {
                    let mut data = &buffer[..n];
                    while !data.is_empty() {
                        if !wait(to.as_raw_fd(), libc::POLLOUT)? {
                            return Ok(());
                        }
                        match to.write(data) {
                            Ok(n) if n > 0 => data = &data[n..],
                            Ok(_) => return Err(ErrorKind::WriteZero.into()),
                            Err(e)
                                if matches!(
                                    e.kind(),
                                    ErrorKind::Interrupted | ErrorKind::WouldBlock
                                ) => {}
                            Err(e) => return Err(e),
                        }
                    }
                }
                Err(e) if matches!(e.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock) => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
    std::thread::Builder::new()
        .name("workspace-https-send".into())
        .spawn(move || {
            let _ = relay(&mut reader, &mut output, &send_cancel);
        })?;
    std::thread::Builder::new()
        .name("workspace-https-recv".into())
        .spawn(move || {
            let _ = relay(&mut input, &mut writer, &cancel);
            let _ = writer.shutdown(Shutdown::Write);
        })?;
    Ok(guest.into())
}

#[cfg(feature = "test-hooks")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_IsolatedAppineProbeService_runExecutable<'l>(
    mut env: JNIEnv<'l>,
    _: JObject<'l>,
    fd: jint,
) -> jint {
    guarded!("IsolatedAppineProbe.runExecutable", throws env, -1, {
        let run = || -> Result<jint, Box<dyn std::error::Error>> {
            // The Binder parcel owns the input descriptor, not the guest loader.
            let file = std::fs::File::from(duplicate_fd(fd)?);
            let machine = Machine::start(&MachineOptions::default())?;
            let pid = machine.spawn_from_file(b"isolated-probe", file)?;
            Ok(match machine.wait(pid) {
                ExitStatus::Exited(code) => code,
                ExitStatus::Signaled { signal, .. } => -signal.number(),
            })
        };
        match run() {
            Ok(code) => code,
            Err(error) => {
                throw(&mut env, error.to_string());
                -1
            }
        }
    })
}

#[cfg(feature = "test-hooks")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_IsolatedAppineProbeService_bumpMappedByte<'l>(
    mut env: JNIEnv<'l>,
    _: JObject<'l>,
    fd: jint,
    keep_mapped: jboolean,
) -> jint {
    use std::os::fd::{FromRawFd, OwnedFd};

    guarded!("IsolatedAppineProbe.bumpMappedByte", throws env, -1, {
        // The revoke probe transfers ownership so it can test the mapping without an open FD.
        let owned = (keep_mapped != 0).then(|| unsafe { OwnedFd::from_raw_fd(fd) });
        // The private test supplies a nonempty regular file and does not resize it.
        let map = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                1,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd,
                0,
            )
        };
        if map == libc::MAP_FAILED {
            throw(&mut env, std::io::Error::last_os_error().to_string());
            return -1;
        }
        drop(owned);
        let byte = map.cast::<u8>();
        let before = unsafe { byte.read() };
        unsafe { byte.write(before.wrapping_add(1)) };
        let sync = unsafe { libc::msync(map, 1, libc::MS_SYNC) };
        let error = (sync < 0).then(std::io::Error::last_os_error);
        // The revoke probe deliberately leaves its mapping live after closing the FD.
        let unmap = if keep_mapped == 0 || error.is_some() {
            unsafe { libc::munmap(map, 1) }
        } else {
            0
        };
        if let Some(error) = error.or_else(|| (unmap < 0).then(std::io::Error::last_os_error)) {
            throw(&mut env, error.to_string());
            return -1;
        }
        jint::from(before)
    })
}

/// Boots by `/etc/inittab` (the kernel/boot map): blocks until the sysinit and wait commands
/// have all finished.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_NativeMachine_boot<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
) {
    guarded!("NativeMachine.boot", (), {
        if let Some(m) = machine(handle) {
            m.boot();
        }
    })
}

/// The host's default network changed: the routing table the guest sees becomes `routes` (each
/// entry as in [`parse_route`]); with null it goes back to being synthesised from the interfaces'
/// addresses.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_NativeMachine_setRoutes<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    routes: JObject<'l>,
) {
    guarded!("NativeMachine.setRoutes", (), {
        let routes = if routes.is_null() {
            None
        } else {
            let Some(lines) = strings(&mut env, &JObjectArray::from(routes)) else {
                return;
            };
            Some(
                lines
                    .iter()
                    .filter_map(|l| parse_route(std::str::from_utf8(l).ok()?))
                    .collect(),
            )
        };
        if let Some(m) = machine(handle) {
            m.set_routes(routes);
        }
    })
}

/// One route passed in from `NativeMachine.kt`:
/// `<destination network in hex>/<prefix length> <gateway in hex or -> <interface>`. The metric is
/// the same as for the same route on Linux: 0 for IPv4; for IPv6, 1024 for the default route (RA)
/// and 256 for others (the networks the kernel adds for addresses).
fn parse_route(line: &str) -> Option<HostRoute> {
    // Slicing by bytes needs ASCII: a multi-byte character would split and panic, which `guarded!`
    // would turn into a failed setRoutes call setting none of the routes
    let hex = |s: &str| -> Option<Vec<u8>> {
        (s.is_ascii() && s.len().is_multiple_of(2))
            .then(|| {
                (0..s.len() / 2)
                    .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok())
                    .collect()
            })
            .flatten()
    };
    let mut f = line.split_whitespace();
    let (dst, prefix) = f.next()?.split_once('/')?;
    let (dst, prefix): (Vec<u8>, u8) = (hex(dst)?, prefix.parse().ok()?);
    let gateway = match f.next()? {
        "-" => None,
        g => Some(hex(g)?),
    };
    let iface = f.next()?.to_owned();
    let (family, metric) = match dst.len() {
        4 => (libc::AF_INET, 0),
        16 if prefix == 0 => (libc::AF_INET6, 1024),
        16 => (libc::AF_INET6, 256),
        _ => return None,
    };
    if gateway.as_ref().is_some_and(|g| g.len() != dst.len()) {
        return None;
    }
    Some(HostRoute {
        family,
        dst,
        prefix,
        gateway,
        iface,
        metric,
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_NativeConsole_openConsole<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    rows: jint,
    cols: jint,
) -> jint {
    guarded!("NativeConsole.openConsole", throws env, -1, {
        let (rows, cols) = (rows.clamp(1, 0xffff) as u16, cols.clamp(1, 0xffff) as u16);
        let Some(m) = machine(handle) else {
            throw(&mut env, "the machine is stopped");
            return -1;
        };
        match m.open_console(rows, cols) {
            Ok(id) => id as jint,
            Err(e) => {
                throw(&mut env, format!("cannot open a console: {e}"));
                -1
            }
        }
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_NativeConsole_spawn<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    console: jint,
    program: JString<'l>,
    argv: JObjectArray<'l>,
    envp: JObjectArray<'l>,
) -> jint {
    guarded!("NativeConsole.spawn", throws env, -1, {
        let Some(program) = string(&mut env, &program) else {
            return -1;
        };
        let (Some(argv), Some(envp)) = (strings(&mut env, &argv), strings(&mut env, &envp)) else {
            return -1;
        };
        // Negative: no console, use the host's stdin/stdout/stderr (for the app, /dev/null and logcat)
        let stdio = u32::try_from(console).map_or(Stdio::Host, Stdio::Console);
        let Some(m) = machine(handle) else {
            throw(&mut env, "the machine is stopped");
            return -1;
        };
        match m.spawn(program.as_bytes(), &argv, &envp, stdio) {
            Ok(pid) => pid as jint,
            Err(e) => {
                throw(&mut env, format!("{program}: {e}"));
                -1
            }
        }
    })
}

/// Reads console output: returns the number of bytes read, 0 when the session ended, -1 when the
/// console is closed.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_NativeConsole_read<'l>(
    env: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    console: jint,
    buffer: JByteArray<'l>,
) -> jint {
    guarded!("NativeConsole.read", -1, {
        let Ok(len) = env.get_array_length(&buffer) else {
            return -1;
        };
        let Some(m) = machine(handle) else {
            return -1;
        };
        if len <= 0 {
            return 0;
        }
        let mut buf = vec![0u8; len as usize];
        match m.read_console(console as u32, &mut buf) {
            Ok(n) => {
                // SAFETY: u8 and i8 have the same layout
                let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<i8>(), n) };
                match env.set_byte_array_region(&buffer, 0, bytes) {
                    Ok(()) => n as jint,
                    Err(_) => -1,
                }
            }
            Err(_) => -1,
        }
    })
}

/// Input to a console: returns the number of bytes written, -1 when the session ended or the
/// console is closed.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_NativeConsole_write<'l>(
    env: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    console: jint,
    buffer: JByteArray<'l>,
    offset: jint,
    length: jint,
) -> jint {
    guarded!("NativeConsole.write", -1, {
        let mut data = vec![0i8; length.max(0) as usize];
        if env
            .get_byte_array_region(&buffer, offset, &mut data)
            .is_err()
        {
            return -1;
        }
        // SAFETY: u8 and i8 have the same layout
        let data = unsafe { std::slice::from_raw_parts(data.as_ptr().cast::<u8>(), data.len()) };
        let Some(m) = machine(handle) else {
            return -1;
        };
        let mut done = 0;
        while done < data.len() {
            match m.write_console(console as u32, &data[done..]) {
                Ok(n) => done += n,
                Err(_) => return -1,
            }
        }
        done as jint
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_NativeConsole_resize<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    console: jint,
    rows: jint,
    cols: jint,
) {
    guarded!("NativeConsole.resize", (), {
        if let Some(m) = machine(handle) {
            let _ = m.resize_console(
                console as u32,
                rows.clamp(1, 0xffff) as u16,
                cols.clamp(1, 0xffff) as u16,
            );
        }
    })
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_NativeConsole_closeConsole<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    console: jint,
) {
    guarded!("NativeConsole.closeConsole", (), {
        if let Some(m) = machine(handle) {
            let _ = m.close_console(console as u32);
        }
    })
}

/// Waits for a process to end: returns the exit code, or the negated signal number when a signal
/// terminated it (the same convention as Termux). Once the kernel is stopped, all processes have
/// been ended by SIGKILL.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_NativeConsole_waitFor<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    pid: jint,
) -> jint {
    guarded!("NativeConsole.waitFor", -9, {
        let Some(m) = machine(handle) else {
            return -9;
        };
        match m.wait(pid as u32) {
            ExitStatus::Exited(code) => code,
            ExitStatus::Signaled { signal, .. } => -signal.number(),
        }
    })
}

/// The current directory of the console's foreground process group (where restored tabs and new
/// tabs start): null when it cannot be had (the shell has exited, the handle is invalid). A
/// path that is not UTF-8 is converted with UTF-8 replacement rules.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_NativeConsole_consoleCwd<'l>(
    env: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    console: jint,
) -> jstring {
    guarded!("NativeConsole.consoleCwd", std::ptr::null_mut(), {
        let Some(path) = machine(handle).and_then(|m| m.console_cwd(console as u32).ok()) else {
            return std::ptr::null_mut();
        };
        env.new_string(String::from_utf8_lossy(&path))
            .map(JString::into_raw)
            .unwrap_or(std::ptr::null_mut())
    })
}

/// Snapshots live low-port bindings as consecutive (IP protocol, host port, guest port) triples.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_Native_portMappings(
    env: JNIEnv<'_>,
    _: JClass<'_>,
    handle: jlong,
) -> jlongArray {
    guarded!("Native.portMappings", std::ptr::null_mut(), {
        let Some(rows) = machine(handle).and_then(|m| m.port_mappings()) else {
            return std::ptr::null_mut();
        };
        let values: Vec<_> = rows
            .into_iter()
            .flat_map(|(proto, host, guest)| {
                [jlong::from(proto), jlong::from(host), jlong::from(guest)]
            })
            .collect();
        long_array(&env, &values)
    })
}

const LOGIN_RULE_PATHS: &[&[u8]] = &[
    b"/etc",
    b"/etc/passwd",
    b"/etc/group",
    b"/etc/shadow",
    b"/var/lib/appine/admins",
];

fn format_listens(events: &[appine_kernel::ListenEvent]) -> Vec<String> {
    events
        .iter()
        .map(|e| {
            let bind = if e.dual_stack {
                "*".into()
            } else {
                e.address.to_string()
            };
            format!(
                "{}\t{}\t{}\t{}\t{}",
                e.port, e.host_port, bind, e.interface, e.comm
            )
        })
        .collect()
}

fn format_kills(kills: &[appine_kernel::KillReport]) -> Vec<String> {
    let clean = |s: &str| s.replace(['\t', '\n', '\r', '\u{1e}'], " ");
    kills
        .iter()
        .map(|k| {
            let console = k.console.map_or(-1, i64::from);
            let tail = match &k.reason {
                appine_kernel::KillReason::Bug { report, log, stubs } => {
                    let join = |lines: &[String]| {
                        lines
                            .iter()
                            .map(|l| clean(l))
                            .collect::<Vec<_>>()
                            .join("\u{1e}")
                    };
                    format!("bug\t{}\t{}\t{}", clean(report), join(log), join(stubs))
                }
                appine_kernel::KillReason::OutOfMemory {
                    cgroup,
                    used,
                    limit,
                } => format!(
                    "oom\t{}\t{used}\t{limit}",
                    clean(cgroup.as_deref().unwrap_or(""))
                ),
            };
            format!("{console}\t{}\t{}\t{tail}", k.pid, clean(&k.comm))
        })
        .collect()
}

fn encode_power(power: Option<Power>) -> jint {
    match power {
        None => 0,
        Some(Power::Reboot) => 1,
        Some(Power::Halt) => 2,
        Some(Power::PowerOff) => 3,
    }
}

fn encode_rule_stats(stats: Vec<Option<appine_kernel::vfs::store::Stat>>) -> Vec<jlong> {
    stats
        .into_iter()
        .flat_map(|stat| match stat {
            Some(s) => [s.ino as jlong, s.size as jlong, s.mtime_ns, s.ctime_ns],
            None => [0; 4],
        })
        .collect()
}

/// Takes the ports the guest listened on for the first time on a non-loopback address (design doc
/// §12 item 7): each entry is `<process name>\t<port>\t<host port>` (NativeMachine.kt's format);
/// an empty array when there are none.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_NativeMachine_takeListens<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
) -> jobjectArray {
    guarded!("NativeMachine.takeListens", std::ptr::null_mut(), {
        let lines: Vec<String> = machine(handle)
            .map(|m| m.take_listens())
            .unwrap_or_default()
            .iter()
            .map(|e| format!("{}\t{}\t{}", e.comm, e.port, e.host_port))
            .collect();
        string_array(&mut env, &lines)
    })
}

/// Takes the guest processes the kernel layer ended (kernel bug, engine fault, OOM killer): each
/// entry is `<console or -1>\t<pid>\t<process name>\t<bug|oom>\t<a>\t<b>\t<c>`; for bug, a is the
/// report, b the last few lines of the kernel log and c the unimplemented paths the guest reached
/// most (both separated by U+001E); for oom, a is the cgroup (empty for the app's limit), b and c
/// the usage and the limit (bytes). Newlines, tabs and U+001E inside the fields are replaced by
/// spaces.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_NativeMachine_takeKills<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
) -> jobjectArray {
    guarded!("NativeMachine.takeKills", std::ptr::null_mut(), {
        let Some(m) = machine(handle) else {
            return string_array(&mut env, &[]);
        };
        let kills = m.take_kills();
        let lines = format_kills(&kills);
        let array = string_array(&mut env, &lines);
        if array.is_null() && !kills.is_empty() {
            m.restore_kills(kills);
        }
        array
    })
}

/// The latest hold of the BKL that lasted longer than the watchdog's threshold, ended or not:
/// `<id>\t<seconds>\t<report>\t<kernel log record once ended, else empty>`, or null for none.
/// Does not take the BKL, so the app can call it on the main thread while the worker waits for
/// that hold to end. Tabs and newlines inside the fields are replaced by spaces.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_NativeMachine_bklStall<'l>(
    env: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
) -> jstring {
    guarded!("NativeMachine.bklStall", std::ptr::null_mut(), {
        let Some(s) = machine(handle).and_then(|m| m.stall()) else {
            return std::ptr::null_mut();
        };
        let clean = |s: &str| s.replace(['\t', '\n', '\r'], " ");
        let ended = s.ended.as_deref().map(clean).unwrap_or_default();
        let line = format!("{}\t{}\t{}\t{ended}", s.id, s.secs, clean(&s.report));
        env.new_string(line)
            .map(JString::into_raw)
            .unwrap_or(std::ptr::null_mut())
    })
}

/// Takes the guest's power request (busybox's reboot, halt, poweroff): 0 none, 1 reboot, 2 halt,
/// 3 power off.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_NativeMachine_takePower<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
) -> jint {
    guarded!("NativeMachine.takePower", 0, {
        encode_power(machine(handle).and_then(|m| m.take_power()))
    })
}

/// Number of guest processes still running (not counting init).
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_NativeMachine_processes<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
) -> jint {
    guarded!("NativeMachine.processes", 0, {
        machine(handle).map_or(0, |m| m.processes() as jint)
    })
}

/// Guest CPU nanoseconds, including exited threads; unavailable samples must not imply idleness.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_NativeMachine_guestCpuTime<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
) -> jlong {
    guarded!("NativeMachine.guestCpuTime", -1, {
        machine(handle).map_or(-1, |m| m.cpu_time_ns().min(jlong::MAX as u64) as jlong)
    })
}

/// Identity, size and nanosecond change times of the login rule inputs, excluding access times
/// (reading the inputs to refresh the rules must not trigger another refresh). Entry 1
/// (`/etc/passwd`, elements 4..8) is also read by `Documents.AutoRootsWatcher` to refresh Files
/// roots when `login` is `"auto"`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_Native_loginRuleInputs<'l>(
    env: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
) -> jlongArray {
    guarded!("Native.loginRuleInputs", std::ptr::null_mut(), {
        let Some(stats) = machine(handle).and_then(|m| m.rootfs_stats(LOGIN_RULE_PATHS).ok())
        else {
            return std::ptr::null_mut();
        };
        let stamps = encode_rule_stats(stats);
        long_array(&env, &stamps)
    })
}

/// Enables or disables changed-directory tracking in the running kernel's store.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_Native_setTrackChangedDirs<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    track: jboolean,
) {
    guarded!("Native.setTrackChangedDirs", (), {
        if let Some(m) = machine(handle) {
            m.set_track_changed_dirs(track != 0);
        }
    })
}

/// Takes the directories whose entries the guest changed (written as by [`browse::encode_path`],
/// that is, document IDs): the Files app refreshes them.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_NativeMachine_takeChangedDirs<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
) -> jobjectArray {
    guarded!("NativeMachine.takeChangedDirs", std::ptr::null_mut(), {
        let dirs: Vec<String> = machine(handle)
            .map(|m| m.take_changed_dirs())
            .unwrap_or_default()
            .iter()
            .map(|d| browse::encode_path(d))
            .collect();
        string_array(&mut env, &dirs)
    })
}

/// Moves a freshly allocated local JNI reference `raw` into `out[index]` and deletes the local
/// reference. Returns `false` if `raw` is null or writing the slot failed.
fn set_raw_object_slot(
    env: &mut JNIEnv<'_>,
    out: &JObjectArray<'_>,
    index: i32,
    raw: jobject,
) -> bool {
    if raw.is_null() {
        return false;
    }
    // SAFETY: `raw` is a freshly allocated local JNI reference from `string_array` / `long_array`.
    let obj = unsafe { JObject::from_raw(raw) };
    let set = env.set_object_array_element(out, index, &obj);
    let _ = env.delete_local_ref(obj);
    set.is_ok()
}

/// Drains periodic poll events and samples kernel statistics under one BKL hold.
/// Writes `[power, processes, cpuTime]` into `scalars` and returns a 4-element `Object[]` of
/// `[listens, kills, changedDirs, loginRuleInputs]` (leaving empty/skipped slots null).
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_Native_pollBatch<'l>(
    mut env: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    track_changed_dirs: jboolean,
    sample_login_rules: jboolean,
    scalars: JLongArray<'l>,
) -> jobjectArray {
    guarded!("Native.pollBatch", std::ptr::null_mut(), {
        let Some(m) = machine(handle) else {
            return std::ptr::null_mut();
        };
        let stat_paths: &[&[u8]] = if sample_login_rules != 0 {
            LOGIN_RULE_PATHS
        } else {
            &[]
        };
        let Some(batch) = m.poll(track_changed_dirs != 0, stat_paths) else {
            return std::ptr::null_mut();
        };
        let build = || -> Option<jobjectArray> {
            let scalar_vals = [
                jlong::from(encode_power(batch.power)),
                batch.processes as jlong,
                batch.cpu_time_ns.min(jlong::MAX as u64) as jlong,
            ];
            env.set_long_array_region(&scalars, 0, &scalar_vals).ok()?;
            let out = env
                .new_object_array(4, "java/lang/Object", JObject::null())
                .ok()?;
            if !batch.listens.is_empty() {
                let lines = format_listens(&batch.listens);
                let arr = string_array(&mut env, &lines);
                if !set_raw_object_slot(&mut env, &out, 0, arr as jobject) {
                    return None;
                }
            }
            if !batch.kills.is_empty() {
                let lines = format_kills(&batch.kills);
                let arr = string_array(&mut env, &lines);
                if !set_raw_object_slot(&mut env, &out, 1, arr as jobject) {
                    return None;
                }
            }
            if !batch.changed_dirs.is_empty() {
                let dirs: Vec<String> = batch
                    .changed_dirs
                    .iter()
                    .map(|d| browse::encode_path(d))
                    .collect();
                let arr = string_array(&mut env, &dirs);
                if !set_raw_object_slot(&mut env, &out, 2, arr as jobject) {
                    return None;
                }
            }
            if let Some(stats) = batch.stats {
                let stamps = encode_rule_stats(stats);
                let arr = long_array(&env, &stamps);
                if !set_raw_object_slot(&mut env, &out, 3, arr as jobject) {
                    return None;
                }
            }
            Some(out.into_raw())
        };
        match build() {
            Some(out) => out,
            None => {
                m.restore_kills(batch.kills);
                std::ptr::null_mut()
            }
        }
    })
}

/// Sets a brokered workspace's memory limit ([`Machine::set_memory_limit`]) and returns its memory
/// in use; 0 when the handle is gone or usage cannot be measured.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_WorkspaceNative_setMemoryLimit<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
    limit: jlong,
) -> jlong {
    guarded!("WorkspaceNative.setMemoryLimit", 0, {
        let limit = u64::try_from(limit).ok().filter(|&limit| limit > 0).unwrap_or(u64::MAX);
        machine(handle).map_or(0, |m| i64::try_from(m.set_memory_limit(limit)).unwrap_or(i64::MAX))
    })
}

/// The host is short of memory: drop caches that can be rebuilt (translations kept in the pool and
/// so on) and commit the deferred write transaction.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_NativeMachine_trimMemory<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
) {
    guarded!("NativeMachine.trimMemory", (), {
        if let Some(m) = machine(handle) {
            m.trim_memory();
        }
    })
}

/// Shuts down ([`Machine::shutdown`]): runs the shutdown commands in inittab, sends SIGTERM to all
/// processes, ends those left, and then removes the handle from the table. Other calls keep working
/// during the shutdown commands.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_NativeMachine_shutdown<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
) {
    guarded!("NativeMachine.shutdown", (), {
        if let Some(m) = machine(handle) {
            m.shutdown(Power::PowerOff, appine_kernel::SHUTDOWN_TIMEOUT);
        }
        // Dropped only after the table's lock is released: when this is the last reference, Machine's
        // drop syncs the store and joins threads, and every other call would wait for it
        let m = machines().remove(&handle);
        drop(m);
    })
}

/// Ends all guest processes and removes the handle from the table.
#[unsafe(no_mangle)]
pub extern "system" fn Java_io_github_mthli_appine_NativeMachine_stop<'l>(
    _: JNIEnv<'l>,
    _: JClass<'l>,
    handle: jlong,
) {
    guarded!("NativeMachine.stop", (), {
        // Remove first, then kill: kill_all waits, so the table's lock must not be held
        let m = machines().remove(&handle);
        if let Some(m) = m {
            m.kill_all();
        }
    })
}

/// The Machine of a handle, holding a reference for the duration of the call; None once stopped.
fn machine(handle: jlong) -> Option<Arc<Machine>> {
    machines().get(&handle).cloned()
}

fn machines() -> std::sync::MutexGuard<'static, BTreeMap<jlong, Arc<Machine>>> {
    MACHINES.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---- Backup cancel flags ----

static CANCEL_FLAGS: Mutex<BTreeMap<jlong, Arc<AtomicBool>>> = Mutex::new(BTreeMap::new());
static NEXT_CANCEL_FLAG: AtomicI64 = AtomicI64::new(1);

fn cancel_flags() -> std::sync::MutexGuard<'static, BTreeMap<jlong, Arc<AtomicBool>>> {
    CANCEL_FLAGS.lock().unwrap_or_else(PoisonError::into_inner)
}

fn lookup_cancel_flag(handle: jlong) -> Arc<AtomicBool> {
    if handle == 0 {
        return Arc::new(AtomicBool::new(false));
    }
    cancel_flags()
        .get(&handle)
        .cloned()
        .unwrap_or_else(|| Arc::new(AtomicBool::new(true)))
}

fn dup_fd_as_file(env: &mut JNIEnv<'_>, fd: jint, op: &str) -> Option<std::fs::File> {
    let dup_fd = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if dup_fd < 0 {
        let err = std::io::Error::last_os_error();
        throw(env, format!("cannot duplicate {op} fd: {err}"));
        return None;
    }
    // SAFETY: `dup_fd` is a freshly duplicated file descriptor owned solely by this call.
    Some(unsafe { std::fs::File::from_raw_fd(dup_fd) })
}

fn notify_backup_progress(
    env: &mut JNIEnv<'_>,
    callback: &JObject<'_>,
    done: u64,
    total: u64,
    bytes: u64,
) {
    if !callback.is_null()
        && env
            .call_method(
                callback,
                "onProgress",
                "(JJJ)V",
                &[
                    (done as jlong).into(),
                    (total as jlong).into(),
                    (bytes as jlong).into(),
                ],
            )
            .is_err()
    {
        let _ = env.exception_clear();
    }
}

fn throw_backup_io_error(env: &mut JNIEnv<'_>, op: &str, err: Errno) {
    match err {
        Errno::ECANCELED => throw(env, "backup:canceled"),
        Errno::ENOSPC => throw(env, "backup:nospace"),
        Errno::EINVAL | Errno::ENOTDIR | Errno::EEXIST | Errno::ENOENT | Errno::EPERM
            if op == "import" =>
        {
            throw(env, "backup:invalid_archive");
        }
        other => throw(env, format!("cannot {op} backup: {other}")),
    }
}

// ---- JNI values and errors ----

/// Throws `java.io.IOException`; Kotlin sees it after the JNI call returns.
fn throw(env: &mut JNIEnv<'_>, message: impl AsRef<str>) {
    let _ = env.throw_new("java/io/IOException", message.as_ref());
}

fn string(env: &mut JNIEnv<'_>, s: &JString<'_>) -> Option<String> {
    env.get_string(s).ok().map(Into::into)
}

fn strings(env: &mut JNIEnv<'_>, array: &JObjectArray<'_>) -> Option<Vec<Vec<u8>>> {
    let n = env.get_array_length(array).ok()?;
    let mut out = Vec::with_capacity(n as usize);
    for i in 0..n {
        let item = JString::from(env.get_object_array_element(array, i).ok()?);
        out.push(string(env, &item)?.into_bytes());
        env.delete_local_ref(item).ok()?;
    }
    Some(out)
}

fn string_array(env: &mut JNIEnv<'_>, items: &[String]) -> jobjectArray {
    let Ok(array) = env.new_object_array(items.len() as jint, "java/lang/String", JObject::null())
    else {
        return std::ptr::null_mut();
    };
    for (i, item) in items.iter().enumerate() {
        let Ok(s) = env.new_string(item) else {
            return std::ptr::null_mut();
        };
        let set = env.set_object_array_element(&array, i as jint, &s);
        let _ = env.delete_local_ref(s);
        if set.is_err() {
            return std::ptr::null_mut();
        }
    }
    array.into_raw()
}

fn long_array(env: &JNIEnv<'_>, items: &[jlong]) -> jlongArray {
    let Ok(array) = env.new_long_array(items.len() as jint) else {
        return std::ptr::null_mut();
    };
    if env.set_long_array_region(&array, 0, items).is_err() {
        return std::ptr::null_mut();
    }
    array.into_raw()
}
