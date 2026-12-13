//! Safe `wl_shm_pool` and `wl_buffer` backing with 16 KiB page alignment and `SIGBUS` defense.
//!
//! - Pools whose backing `memfd` has `F_SEAL_SHRINK` set are mapped read-only (`PROT_READ`,
//!   `MAP_SHARED`) aligned to `appine_hal::page_size()` for true zero-copy reads that cannot
//!   raise `SIGBUS`.
//! - Unsealed files and `memfd`s are read via `fstat` validation + `appine_hal::pread`, so a
//!   misbehaving guest that calls `ftruncate` to shrink a committed buffer produces a clean
//!   [`ShmError::Truncated`] instead of killing the host process with `SIGBUS`.

use std::fmt;
use std::os::fd::{AsRawFd, OwnedFd};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};

use crate::protocol::wl_shm;
use crate::scene::Rect;

/// Supported `wl_shm` pixel formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShmFormat {
    /// 32-bit premultiplied ARGB (`[B, G, R, A]` in little-endian memory).
    Argb8888,
    /// 32-bit opaque XRGB (`[B, G, R, X]` in little-endian memory; alpha treated as `0xff`).
    Xrgb8888,
}

impl ShmFormat {
    pub fn from_wl(raw: u32) -> Option<Self> {
        match raw {
            wl_shm::FORMAT_ARGB8888 => Some(Self::Argb8888),
            wl_shm::FORMAT_XRGB8888 => Some(Self::Xrgb8888),
            _ => None,
        }
    }

    pub fn is_opaque(self) -> bool {
        matches!(self, Self::Xrgb8888)
    }
}

/// Errors encountered while validating, mapping, or reading `wl_shm` memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShmError {
    InvalidSize,
    InvalidFormat(u32),
    InvalidStride,
    OutOfBounds,
    Truncated,
    Io(i32),
}

impl fmt::Display for ShmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSize => write!(f, "invalid wl_shm_pool size"),
            Self::InvalidFormat(fmt_id) => write!(f, "unsupported wl_shm format {fmt_id}"),
            Self::InvalidStride => write!(f, "invalid wl_shm buffer dimensions or stride"),
            Self::OutOfBounds => write!(f, "wl_shm buffer exceeds pool bounds"),
            Self::Truncated => write!(f, "wl_shm backing file was truncated"),
            Self::Io(e) => write!(f, "wl_shm host I/O error {e}"),
        }
    }
}

struct SharedMapping {
    base: NonNull<u8>,
    len: usize,
}

// SAFETY: `SharedMapping` is a read-only `MAP_SHARED` mapping whose lifetime is owned by
// `ShmPool` behind an `RwLock`.
unsafe impl Send for SharedMapping {}
unsafe impl Sync for SharedMapping {}

impl Drop for SharedMapping {
    fn drop(&mut self) {
        // SAFETY: `base` and `len` come from `mmap_shared_ro` below.
        unsafe { appine_hal::unmap(self.base, self.len) };
    }
}

fn mmap_shared_ro(fd: i32, size: usize) -> Result<SharedMapping, i32> {
    let page = appine_hal::page_size();
    let map_len = size.div_ceil(page).checked_mul(page).ok_or(libc::ENOMEM)?;
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            map_len,
            libc::PROT_READ,
            libc::MAP_SHARED,
            fd,
            0,
        )
    };
    if ptr == libc::MAP_FAILED {
        return Err(std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO));
    }
    let base = NonNull::new(ptr.cast::<u8>()).expect("mmap returned NULL");
    Ok(SharedMapping { base, len: map_len })
}

fn is_sealed_no_shrink(fd: i32) -> bool {
    let seals = unsafe { libc::fcntl(fd, libc::F_GET_SEALS) };
    seals >= 0 && (seals & libc::F_SEAL_SHRINK) != 0
}

/// Backing storage for a `wl_shm_pool`.
pub struct ShmPool {
    fd: OwnedFd,
    size: usize,
    sealed_no_shrink: bool,
    mapping: Option<SharedMapping>,
}

impl ShmPool {
    /// Validates `size` against the host fd's `st_size` and creates a pool handle.
    pub fn new(fd: OwnedFd, size: i32) -> Result<Self, ShmError> {
        if size <= 0 {
            return Err(ShmError::InvalidSize);
        }
        let size = size as usize;
        let st = appine_hal::fstat(fd.as_raw_fd()).map_err(ShmError::Io)?;
        if (st.st_mode & libc::S_IFMT) != libc::S_IFREG {
            return Err(ShmError::Io(libc::EINVAL));
        }
        if st.st_size < 0 || (st.st_size as u64) < (size as u64) {
            return Err(ShmError::Truncated);
        }

        let sealed_no_shrink = is_sealed_no_shrink(fd.as_raw_fd());
        let mapping = if sealed_no_shrink {
            Some(mmap_shared_ro(fd.as_raw_fd(), size).map_err(ShmError::Io)?)
        } else {
            None
        };

        Ok(Self {
            fd,
            size,
            sealed_no_shrink,
            mapping,
        })
    }

    pub fn size(&self) -> usize {
        self.size
    }

    pub fn is_sealed_no_shrink(&self) -> bool {
        self.sealed_no_shrink
    }

    /// Grows the pool to `new_size` bytes (`wl_shm_pool.resize` forbids shrinking).
    pub fn resize(&mut self, new_size: i32) -> Result<(), ShmError> {
        if new_size < 0 {
            return Err(ShmError::InvalidSize);
        }
        let new_size = new_size as usize;
        if new_size < self.size {
            return Err(ShmError::InvalidSize);
        }
        if new_size == self.size {
            return Ok(());
        }
        let st = appine_hal::fstat(self.fd.as_raw_fd()).map_err(ShmError::Io)?;
        if st.st_size < 0 || (st.st_size as u64) < (new_size as u64) {
            return Err(ShmError::Truncated);
        }
        if self.sealed_no_shrink {
            let new_map = mmap_shared_ro(self.fd.as_raw_fd(), new_size).map_err(ShmError::Io)?;
            self.mapping = Some(new_map);
        }
        self.size = new_size;
        Ok(())
    }

    /// Safely copies `[offset .. offset + dst.len()]` from the pool into `dst`.
    fn read_exact(&self, offset: usize, dst: &mut [u8]) -> Result<(), ShmError> {
        let end = offset.checked_add(dst.len()).ok_or(ShmError::OutOfBounds)?;
        if end > self.size {
            return Err(ShmError::OutOfBounds);
        }
        if let Some(map) = &self.mapping {
            // SAFETY: `sealed_no_shrink` guarantees the backing file cannot shrink below `self.size`
            // and `map.len >= self.size >= end`.
            let src =
                unsafe { std::slice::from_raw_parts(map.base.as_ptr().add(offset), dst.len()) };
            dst.copy_from_slice(src);
            return Ok(());
        }

        // Unsealed fd: verify file size then pread so guest ftruncate cannot trigger SIGBUS.
        let st = appine_hal::fstat(self.fd.as_raw_fd()).map_err(ShmError::Io)?;
        if st.st_size < 0 || (st.st_size as u64) < (end as u64) {
            return Err(ShmError::Truncated);
        }
        let mut done = 0usize;
        while done < dst.len() {
            let off = (offset + done) as u64;
            match appine_hal::pread(self.fd.as_raw_fd(), &mut dst[done..], off) {
                Ok(0) => return Err(ShmError::Truncated),
                Ok(n) => done += n,
                Err(e) if e == libc::EINTR => continue,
                Err(e) => return Err(ShmError::Io(e)),
            }
        }
        Ok(())
    }
}

/// Identifies a client's `wl_buffer` object so the compositor can emit `wl_buffer.release` once
/// the host renderer has uploaded its pixels.
#[derive(Debug, Clone)]
pub struct BufferReleaseToken {
    pub(crate) client_id: u64,
    pub(crate) object_id: u32,
    pub(crate) released: Arc<AtomicBool>,
}

impl BufferReleaseToken {
    pub fn new(client_id: u64, object_id: u32) -> Self {
        Self {
            client_id,
            object_id,
            released: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Marks this token released, returning `true` only on the first transition.
    pub(crate) fn claim_release(&self) -> bool {
        !self.released.swap(true, Ordering::AcqRel)
    }

    pub fn is_released(&self) -> bool {
        self.released.load(Ordering::Acquire)
    }
}

/// Immutable geometry and pool reference for a `wl_shm` `wl_buffer`.
#[derive(Clone)]
pub struct ShmBuffer {
    pool: Arc<RwLock<ShmPool>>,
    offset: usize,
    width: i32,
    height: i32,
    stride: usize,
    format: ShmFormat,
    release: BufferReleaseToken,
}

impl fmt::Debug for ShmBuffer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ShmBuffer")
            .field("offset", &self.offset)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("stride", &self.stride)
            .field("format", &self.format)
            .finish()
    }
}

impl ShmBuffer {
    /// Validates parameters against `pool` and creates a `ShmBuffer`.
    pub fn new(
        pool: Arc<RwLock<ShmPool>>,
        offset: i32,
        width: i32,
        height: i32,
        stride: i32,
        format: u32,
        release: BufferReleaseToken,
    ) -> Result<Self, ShmError> {
        let format = ShmFormat::from_wl(format).ok_or(ShmError::InvalidFormat(format))?;
        if offset < 0 || width <= 0 || height <= 0 || stride <= 0 {
            return Err(ShmError::InvalidStride);
        }
        let min_stride = (width as usize)
            .checked_mul(4)
            .ok_or(ShmError::InvalidStride)?;
        let stride_u = stride as usize;
        if stride_u < min_stride {
            return Err(ShmError::InvalidStride);
        }
        let byte_len = (height as usize)
            .checked_mul(stride_u)
            .ok_or(ShmError::OutOfBounds)?;
        let end = (offset as usize)
            .checked_add(byte_len)
            .ok_or(ShmError::OutOfBounds)?;
        let guard = pool.read().unwrap_or_else(|e| e.into_inner());
        if end > guard.size() {
            return Err(ShmError::OutOfBounds);
        }
        drop(guard);

        Ok(Self {
            pool,
            offset: offset as usize,
            width,
            height,
            stride: stride_u,
            format,
            release,
        })
    }

    pub fn width(&self) -> i32 {
        self.width
    }

    pub fn height(&self) -> i32 {
        self.height
    }

    pub fn stride(&self) -> usize {
        self.stride
    }

    pub fn format(&self) -> ShmFormat {
        self.format
    }

    pub fn release_token(&self) -> &BufferReleaseToken {
        &self.release
    }

    /// Returns a clone of this buffer with a fresh unreleased [`BufferReleaseToken`], used each
    /// time a client attaches a buffer to a `wl_surface` so reused buffers receive a matching
    /// `wl_buffer.release` event per commit.
    pub fn clone_for_attach(&self) -> Self {
        Self {
            pool: Arc::clone(&self.pool),
            offset: self.offset,
            width: self.width,
            height: self.height,
            stride: self.stride,
            format: self.format,
            release: BufferReleaseToken::new(self.release.client_id, self.release.object_id),
        }
    }

    /// Validates that the backing file has not been truncated below this buffer's end offset.
    pub fn validate_backing_size(&self) -> Result<(), ShmError> {
        let guard = self.pool.read().unwrap_or_else(|e| e.into_inner());
        let len = (self.height as usize)
            .checked_mul(self.stride)
            .ok_or(ShmError::OutOfBounds)?;
        let end = self.offset.checked_add(len).ok_or(ShmError::OutOfBounds)?;
        if end > guard.size() {
            return Err(ShmError::OutOfBounds);
        }
        if !guard.sealed_no_shrink {
            let st = appine_hal::fstat(guard.fd.as_raw_fd()).map_err(ShmError::Io)?;
            if st.st_size < 0 || (st.st_size as u64) < (end as u64) {
                return Err(ShmError::Truncated);
            }
        }
        Ok(())
    }

    /// Borrows the zero-copy mapped buffer slice (`height * stride` bytes) directly when the
    /// backing memfd is sealed with `F_SEAL_SHRINK`. Returns `None` for unsealed pools.
    pub fn with_sealed_bytes<R>(&self, f: impl FnOnce(&[u8]) -> R) -> Option<R> {
        let guard = self.pool.read().unwrap_or_else(|e| e.into_inner());
        let map = guard.mapping.as_ref()?;
        let len = (self.height as usize).checked_mul(self.stride)?;
        let end = self.offset.checked_add(len)?;
        if end > guard.size() {
            return None;
        }
        // SAFETY: `sealed_no_shrink` guarantees the mapping cannot raise SIGBUS within `guard.size()`.
        let slice = unsafe { std::slice::from_raw_parts(map.base.as_ptr().add(self.offset), len) };
        Some(f(slice))
    }

    /// Reads a sub-rectangle of pixels in raw little-endian Wayland byte order (`BGRA`/`BGRX`),
    /// tightly packed (`rect.width * 4` bytes per row), into `out`.
    pub fn read_rect_bgra(&self, rect: Rect, out: &mut Vec<u8>) -> Result<(), ShmError> {
        let bounds = Rect::new(0, 0, self.width, self.height);
        let clipped = rect.intersect(bounds);
        if clipped.is_empty() {
            out.clear();
            return Ok(());
        }
        let w = clipped.width as usize;
        let h = clipped.height as usize;
        let row_bytes = w * 4;
        out.resize(row_bytes * h, 0);

        let guard = self.pool.read().unwrap_or_else(|e| e.into_inner());
        let x_bytes = (clipped.x as usize) * 4;
        if x_bytes == 0 && row_bytes == self.stride {
            let start = self.offset + (clipped.y as usize) * self.stride;
            guard.read_exact(start, out)?;
        } else {
            for row in 0..h {
                let src_off = self.offset + ((clipped.y as usize) + row) * self.stride + x_bytes;
                let dst_off = row * row_bytes;
                guard.read_exact(src_off, &mut out[dst_off..dst_off + row_bytes])?;
            }
        }
        Ok(())
    }

    /// Reads the entire buffer and converts it to tightly-packed RGBA8888 (`[R, G, B, A]`),
    /// setting alpha to `0xff` for `XRGB8888`.
    pub fn read_full_rgba(&self) -> Result<Vec<u8>, ShmError> {
        let mut raw = Vec::new();
        self.read_rect_bgra(Rect::new(0, 0, self.width, self.height), &mut raw)?;
        bgra_to_rgba_in_place(&mut raw, self.format.is_opaque());
        Ok(raw)
    }
}

/// Converts tightly-packed little-endian `BGRA`/`BGRX` pixels to `RGBA8888` in place.
pub fn bgra_to_rgba_in_place(pixels: &mut [u8], force_opaque: bool) {
    for px in pixels.chunks_exact_mut(4) {
        px.swap(0, 2);
        if force_opaque {
            px[3] = 0xff;
        }
    }
}

/// Host-visible committed surface buffer.
///
/// Leaves an enum slot for future `zwp_linux_dmabuf_v1` / Venus AHB buffers without changing the
/// scene snapshot abstraction.
#[derive(Debug, Clone)]
pub enum SurfaceBuffer {
    Shm(Arc<ShmBuffer>),
}

impl SurfaceBuffer {
    pub fn width(&self) -> i32 {
        match self {
            Self::Shm(b) => b.width(),
        }
    }

    pub fn height(&self) -> i32 {
        match self {
            Self::Shm(b) => b.height(),
        }
    }

    pub fn is_opaque_format(&self) -> bool {
        match self {
            Self::Shm(b) => b.format().is_opaque(),
        }
    }

    pub fn as_shm(&self) -> &Arc<ShmBuffer> {
        match self {
            Self::Shm(b) => b,
        }
    }

    pub fn release_token(&self) -> &BufferReleaseToken {
        match self {
            Self::Shm(b) => b.release_token(),
        }
    }
}
