//! The translation cache of a brokered workspace. The isolated worker cannot open the cache
//! directory, so a host thread keeps it and passes one file at a time over a socket of its own:
//! the cache is used off the kernel lock, which the store's socket needs.
//!
//! An image is code the next worker runs, so a workspace only ever sees its own. The host never
//! reads or runs one.

use std::ffi::{CStr, CString};
use std::fs::File;
use std::io::{self, ErrorKind, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::thread::JoinHandle;

use super::broker_wire::Channel;
use crate::dbt_cache::{self, MAX_CACHE_FILES};

const OPEN: u8 = 1;
const CREATE: u8 = 2;
const PUBLISH: u8 = 3;

/// Every workspace has a cache of its own, so each gets less than a single shared one.
const MAX_BYTES: u64 = 256 << 20;

/// The worker's end.
pub(crate) struct Client(Mutex<Channel>);

impl Client {
    pub(super) fn new(sock: File) -> Self {
        let sock = UnixStream::from(std::os::fd::OwnedFd::from(sock));
        Self(Mutex::new(Channel::untimed(sock)))
    }

    fn call(&self, tag: u8, name: &CStr) -> io::Result<Option<File>> {
        let channel = self.0.lock().unwrap();
        channel.send(&[&[tag], name.to_bytes()].concat(), None)?;
        let (reply, file) = channel.recv()?;
        match reply.try_into().map(i32::from_le_bytes) {
            Ok(0) => Ok(file),
            Ok(errno) => Err(io::Error::from_raw_os_error(errno)),
            Err(_) => Err(ErrorKind::InvalidData.into()),
        }
    }

    pub fn open(&self, name: &CStr) -> io::Result<File> {
        self.call(OPEN, name)?
            .ok_or_else(|| ErrorKind::InvalidData.into())
    }

    /// Callers hold the cache's writer lock: the host keeps one unpublished file.
    pub fn publish(&self, name: &CStr, image: &[u8]) -> io::Result<()> {
        let mut file = self
            .call(CREATE, name)?
            .ok_or(io::Error::from(ErrorKind::InvalidData))?;
        file.write_all(image)?;
        self.call(PUBLISH, name).map(drop)
    }
}

/// The host's end: a thread that ends with this value.
pub(super) struct Host {
    sock: UnixStream,
    thread: Option<JoinHandle<()>>,
}

impl Host {
    /// Serves the cache in `dir`; the file is the worker's end of the socket.
    pub fn start(dir: PathBuf) -> io::Result<(Self, File)> {
        let (sock, worker) = UnixStream::pair()?;
        let channel = Channel::new(sock.try_clone()?)?;
        let thread = std::thread::Builder::new()
            .name("porthole-dbt".into())
            .spawn(move || serve(&dir, &channel))?;
        let host = Self {
            sock,
            thread: Some(thread),
        };
        Ok((host, File::from(std::os::fd::OwnedFd::from(worker))))
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        let _ = self.sock.shutdown(std::net::Shutdown::Both);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// A file being written by the worker, removed unless it is published.
struct Unpublished<'a> {
    dir: &'a File,
    name: CString,
    file: File,
}

impl Drop for Unpublished<'_> {
    fn drop(&mut self) {
        let _ = appine_hal::unlink_at(self.dir.as_raw_fd(), &self.name);
    }
}

fn serve(dir: &Path, channel: &Channel) {
    // Without a directory the worker sees a hang-up and translates everything itself
    let Ok(dir) = dbt_cache::lock_cache_dir(dir) else {
        return;
    };
    let mut unpublished = None;
    while channel.wait_request().is_ok() {
        let Ok((request, None)) = channel.recv() else {
            return;
        };
        let result = answer(&dir, &request, &mut unpublished);
        let errno = result
            .as_ref()
            .err()
            .map_or(0, |e| e.raw_os_error().unwrap_or(libc::EIO));
        let file = result.ok().flatten();
        if channel.send(&errno.to_le_bytes(), file.as_ref()).is_err() {
            return;
        }
    }
}

fn answer<'a>(
    dir: &'a File,
    request: &[u8],
    unpublished: &mut Option<Unpublished<'a>>,
) -> io::Result<Option<File>> {
    let invalid = || io::Error::from_raw_os_error(libc::EINVAL);
    let (&tag, name) = request.split_first().ok_or_else(invalid)?;
    let hash = name.strip_suffix(b".dbt").ok_or_else(invalid)?;
    if hash.len() != 32 || !hash.iter().all(u8::is_ascii_hexdigit) {
        return Err(invalid());
    }
    let name = CString::new(name).map_err(|_| invalid())?;
    match tag {
        OPEN => dbt_cache::open_image(dir, &name).map(Some),
        CREATE => {
            *unpublished = None;
            let (temp, file) = dbt_cache::create_temp(dir.as_raw_fd())?;
            let given = file.try_clone()?;
            *unpublished = Some(Unpublished {
                dir,
                name: temp,
                file,
            });
            Ok(Some(given))
        }
        PUBLISH => {
            let new = unpublished.take().ok_or_else(invalid)?;
            if new.file.metadata()?.len() > MAX_BYTES {
                return Err(io::Error::from_raw_os_error(libc::EFBIG));
            }
            dbt_cache::rename_image(dir, &new.name, &name)?;
            dbt_cache::evict(dir, &name, MAX_BYTES, MAX_CACHE_FILES);
            Ok(None)
        }
        _ => Err(invalid()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;

    const NAME: &CStr = c"0123456789abcdef0123456789abcdef.dbt";

    fn files(dir: &Path) -> Vec<String> {
        let entries = std::fs::read_dir(dir).unwrap();
        entries
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect()
    }

    #[test]
    fn images_outlive_the_worker_and_nothing_else_is_reachable() {
        let dir = std::env::temp_dir().join(format!("appine-translations-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let (host, sock) = Host::start(dir.clone()).unwrap();
        let client = Client::new(sock);
        let errno = |e: io::Error| e.raw_os_error();
        assert_eq!(
            client.open(NAME).map_err(errno).err(),
            Some(Some(libc::ENOENT))
        );
        client.publish(NAME, b"old").unwrap();
        let mut old = client.open(NAME).unwrap();
        client.publish(NAME, b"new image").unwrap();
        // A mapping of the old image keeps its bytes: publishing never writes in place
        let mut text = String::new();
        old.read_to_string(&mut text).unwrap();
        assert_eq!(text, "old");
        // What is handed out for reading cannot be written
        assert!(old.write_all(b"x").is_err());

        std::fs::write(dir.with_extension("secret"), b"host").unwrap();
        for name in [
            c"../secret",
            c"",
            c".dbt",
            c"../0123456789abcdef0123456789abc.dbt",
            c"0123456789abcdef0123456789abcdef.tmp",
        ] {
            assert_eq!(
                client.open(name).map_err(errno).err(),
                Some(Some(libc::EINVAL))
            );
            assert_eq!(
                client.publish(name, b"x").map_err(errno),
                Err(Some(libc::EINVAL))
            );
        }
        // Over the limit: refused, and the old image stays
        client
            .call(CREATE, NAME)
            .unwrap()
            .unwrap()
            .set_len(MAX_BYTES + 1)
            .unwrap();
        assert_eq!(
            client.call(PUBLISH, NAME).map_err(errno).err(),
            Some(Some(libc::EFBIG))
        );
        assert_eq!(files(&dir), [NAME.to_str().unwrap()]);

        // A worker killed while writing leaves nothing behind, and the next one finds the image
        client
            .call(CREATE, NAME)
            .unwrap()
            .unwrap()
            .write_all(b"half")
            .unwrap();
        assert_eq!(files(&dir).len(), 2);
        drop(client);
        drop(host);
        assert_eq!(files(&dir), [NAME.to_str().unwrap()]);
        let (host, sock) = Host::start(dir.clone()).unwrap();
        let client = Client::new(sock);
        assert_eq!(client.open(NAME).unwrap().metadata().unwrap().size(), 9);
        // Cut off by the host, the worker gets an error, not a wait
        drop(host);
        assert!(client.open(NAME).is_err());
        let _ = std::fs::remove_file(dir.with_extension("secret"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
