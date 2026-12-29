#[cfg(feature = "runtime-tokio")]
use std::mem::MaybeUninit;
use std::{
    collections::VecDeque,
    mem,
    path::{Path, PathBuf},
    pin::Pin,
    str,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    task::{Context, Poll},
};

#[cfg(feature = "runtime-smol")]
use async_fs as fs;
use futures_core::ready;
#[cfg(feature = "runtime-smol")]
use futures_lite::{
    io::{self, AsyncRead as Read, AsyncReadExt},
    stream::{Stream, StreamExt},
};
#[cfg(feature = "runtime-tokio")]
use tokio::{
    fs,
    io::{self, AsyncRead as Read, AsyncReadExt},
};
#[cfg(feature = "runtime-tokio")]
use tokio_stream::{Stream, StreamExt};

use crate::{
    Entry, EntryType, GnuExtSparseHeader, GnuSparseHeader, Header,
    entry::{EntryFields, EntryIo, SmallFile},
    error::TarError,
    fs_canonicalize, other,
    pax::{self, pax_extensions},
    symlink_metadata,
};

/// The most small files `Archive::unpack` writes in one blocking call.
const MAX_BATCH_FILES: usize = 256;

/// The most data `Archive::unpack` holds before writing its small files.
const MAX_BATCH_BYTES: usize = 1024 * 1024;

/// A top-level representation of an archive file.
///
/// This archive can have an entry added to it and it can be iterated over.
///
/// The archive reads in pieces as small as a 512-byte header. Wrap a
/// `tokio::fs::File` in a `BufReader`, because each of its reads is a
/// blocking call.
#[derive(Debug)]
pub struct Archive<R: Read + Unpin> {
    inner: Arc<Mutex<ArchiveInner<R>>>,
}

impl<R: Read + Unpin> Clone for Archive<R> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
        }
    }
}

#[derive(Debug)]
pub(crate) struct ArchiveInner<R: Read + Unpin> {
    pos: u64,
    unpack_xattrs: bool,
    preserve_permissions: bool,
    mask: u32,
    preserve_mtime: bool,
    ignore_zeros: bool,
    max_pax_extension_size: u64,
    max_global_pax_extensions_size: u64,
    max_gnu_extension_size: u64,
    max_sparse_continuation_blocks: u64,
    max_sparse_entries: u64,
    max_total_extension_size: u64,
    total_extension_size: u64,
    remaining_physical_entries: u64,
    global_pax_extensions_size: u64,
    obj: R,
}

/// Configure the archive.
#[derive(Debug)]
pub struct ArchiveBuilder<R: Read + Unpin> {
    obj: R,
    unpack_xattrs: bool,
    preserve_permissions: bool,
    mask: u32,
    preserve_mtime: bool,
    ignore_zeros: bool,
    max_pax_extension_size: u64,
    max_global_pax_extensions_size: u64,
    max_gnu_extension_size: u64,
    max_gnu_sparse_map_size: u64,
    max_sparse_continuation_blocks: u64,
    max_sparse_entries: u64,
    max_total_extension_size: u64,
    max_physical_entries: u64,
}

impl<R: Read + Unpin> ArchiveBuilder<R> {
    /// Create a new builder.
    pub fn new(obj: R) -> Self {
        Self {
            unpack_xattrs: false,
            preserve_permissions: false,
            mask: 0o022,
            preserve_mtime: true,
            ignore_zeros: false,
            max_pax_extension_size: 256 * 1024,
            max_global_pax_extensions_size: 1024 * 1024,
            max_gnu_extension_size: 128 * 1024,
            max_gnu_sparse_map_size: 1024 * 1024,
            max_sparse_continuation_blocks: u64::MAX,
            max_sparse_entries: u64::MAX,
            max_total_extension_size: u64::MAX,
            max_physical_entries: u64::MAX,
            obj,
        }
    }

    /// Indicate whether extended file attributes (xattrs on Unix) are preserved
    /// when unpacking this archive.
    ///
    /// This flag is disabled by default and is currently only implemented on
    /// Unix using xattr support. This may eventually be implemented for
    /// Windows, however, if other archive implementations are found which do
    /// this as well.
    pub fn set_unpack_xattrs(mut self, unpack_xattrs: bool) -> Self {
        self.unpack_xattrs = unpack_xattrs;
        self
    }

    /// Indicate whether extended permissions (like suid on Unix) are preserved
    /// when unpacking this entry.
    ///
    /// This flag is disabled by default and is currently only implemented on
    /// Unix.
    pub fn set_preserve_permissions(mut self, preserve: bool) -> Self {
        self.preserve_permissions = preserve;
        self
    }

    /// Sets the permission bits cleared when unpacking, as a umask clears them.
    ///
    /// The default `0o022` clears group and other write. Only Unix applies a mask.
    pub fn set_mask(mut self, mask: u32) -> Self {
        self.mask = mask;
        self
    }

    /// Indicate whether access time information is preserved when unpacking
    /// this entry.
    ///
    /// This flag is enabled by default.
    pub fn set_preserve_mtime(mut self, preserve: bool) -> Self {
        self.preserve_mtime = preserve;
        self
    }

    /// Ignore zeroed headers, which would otherwise indicate to the archive that it has no more
    /// entries.
    ///
    /// This can be used in case multiple tar archives have been concatenated together.
    pub fn set_ignore_zeros(mut self, ignore_zeros: bool) -> Self {
        self.ignore_zeros = ignore_zeros;
        self
    }

    /// Sets the largest pax header body read, local or global.
    ///
    /// A larger header is rejected before its body is read. The default is
    /// 256 KiB.
    pub fn set_max_pax_extension_size(mut self, size: u64) -> Self {
        self.max_pax_extension_size = size;
        self
    }

    /// Sets the largest total of the archive's pax global header bodies.
    ///
    /// A global header past it is rejected before its body is read. The default
    /// is 1 MiB.
    pub fn set_max_global_pax_extensions_size(mut self, size: u64) -> Self {
        self.max_global_pax_extensions_size = size;
        self
    }

    /// Sets the largest GNU long name or link read.
    ///
    /// A larger one is rejected before it is read. The default is 128 KiB.
    pub fn set_max_gnu_extension_size(mut self, size: u64) -> Self {
        self.max_gnu_extension_size = size;
        self
    }

    /// Limits the combined body bytes of local and global pax headers and
    /// GNU long names and links, excluding padding. Checked before reading
    /// each body, including in [`Archive::entries_raw`]. Zero rejects these
    /// headers even when their bodies are empty. Unlimited by default.
    pub fn set_max_total_extension_size(mut self, size: u64) -> Self {
        self.max_total_extension_size = size;
        self
    }

    /// Limits the number of physical entry headers in the archive.
    ///
    /// Counts extension headers even when [`Archive::entries`] folds them into
    /// a member. Zero blocks and GNU sparse continuation blocks do not count.
    /// Also applies to [`Archive::entries_raw`]. Unlimited by default.
    pub fn set_max_physical_entries(mut self, count: u64) -> Self {
        self.max_physical_entries = count;
        self
    }

    /// Sets the largest GNU sparse map read, in bytes of its extension headers.
    ///
    /// The default is 1 MiB.
    pub fn set_max_gnu_sparse_map_size(mut self, size: u64) -> Self {
        self.max_gnu_sparse_map_size = size;
        self
    }

    /// Limits the nonempty map entries in each GNU sparse file, counting
    /// the main header and all continuation blocks. Unlimited by default.
    /// [`Archive::entries_raw`] does not interpret sparse maps.
    pub fn set_max_sparse_entries(mut self, count: u64) -> Self {
        self.max_sparse_entries = count;
        self
    }

    /// Limits the 512-byte continuation blocks read for each GNU sparse file.
    ///
    /// The stricter of this limit and [`Self::set_max_gnu_sparse_map_size`]
    /// applies before each read. By default only the byte limit applies.
    /// [`Archive::entries_raw`] does not interpret sparse maps.
    pub fn set_max_sparse_continuation_blocks(mut self, count: u64) -> Self {
        self.max_sparse_continuation_blocks = count;
        self
    }

    /// Construct the archive, ready to accept inputs.
    pub fn build(self) -> Archive<R> {
        let Self {
            unpack_xattrs,
            preserve_permissions,
            mask,
            preserve_mtime,
            ignore_zeros,
            max_pax_extension_size,
            max_global_pax_extensions_size,
            max_gnu_extension_size,
            max_gnu_sparse_map_size,
            max_sparse_continuation_blocks,
            max_sparse_entries,
            max_total_extension_size,
            max_physical_entries,
            obj,
        } = self;

        Archive {
            inner: Arc::new(Mutex::new(ArchiveInner {
                unpack_xattrs,
                preserve_permissions,
                mask,
                preserve_mtime,
                ignore_zeros,
                max_pax_extension_size,
                max_global_pax_extensions_size,
                max_gnu_extension_size,
                max_sparse_continuation_blocks: max_sparse_continuation_blocks
                    .min(max_gnu_sparse_map_size / 512),
                max_sparse_entries,
                max_total_extension_size,
                total_extension_size: 0,
                remaining_physical_entries: max_physical_entries,
                global_pax_extensions_size: 0,
                obj,
                pos: 0,
            })),
        }
    }
}

impl<R: Read + Unpin> Archive<R> {
    /// Create a new archive with the underlying object as the reader.
    pub fn new(obj: R) -> Self {
        ArchiveBuilder::new(obj).build()
    }

    /// Unwrap this archive, returning the underlying object.
    pub fn into_inner(self) -> Result<R, Self> {
        match Arc::try_unwrap(self.inner) {
            Ok(inner) => Ok(inner
                .into_inner()
                .unwrap_or_else(PoisonError::into_inner)
                .obj),
            Err(inner) => Err(Self { inner }),
        }
    }

    /// Locks the archive's state, failing once a panic in its reader poisoned the lock.
    fn lock(&self) -> io::Result<MutexGuard<'_, ArchiveInner<R>>> {
        self.inner
            .lock()
            .map_err(|_| other("the archive's reader panicked while it was in use"))
    }

    /// Construct an stream over the entries in this archive.
    ///
    /// Note that care must be taken to consider each entry within an archive in
    /// sequence. If entries are processed out of sequence (from what the
    /// stream returns), then the contents read for each entry may be
    /// corrupted. The stream ends after its first error.
    pub fn entries(self) -> io::Result<Entries<R>> {
        if self.lock()?.pos != 0 {
            return Err(other(
                "cannot call entries unless archive is at \
                 position 0",
            ));
        }

        Ok(Entries {
            archive: self,
            current: State::default(),
            fields: None,
            extension_body: Vec::new(),
            gnu_longlink: None,
            gnu_longname: None,
            pax_extensions: None,
            is_v7_archive: None,
            is_done: false,
        })
    }

    /// Construct an stream over the raw entries in this archive.
    ///
    /// Note that care must be taken to consider each entry within an archive in
    /// sequence. If entries are processed out of sequence (from what the
    /// stream returns), then the contents read for each entry may be
    /// corrupted. The stream ends after its first error.
    pub fn entries_raw(self) -> io::Result<RawEntries<R>> {
        if self.lock()?.pos != 0 {
            return Err(other(
                "cannot call entries_raw unless archive is at \
                 position 0",
            ));
        }

        Ok(RawEntries {
            archive: self,
            current: (0, None, 0),
            is_done: false,
        })
    }

    /// Unpacks the contents tarball into the specified `dst`.
    ///
    /// This function will iterate over the entire contents of this tarball,
    /// extracting each file in turn to the location specified by the entry's
    /// path name.
    ///
    /// This operation is relatively sensitive in that it will not write files
    /// outside of the path specified by `dst`. Files in the archive which have
    /// a '..' in their path are skipped during the unpacking process.
    ///
    /// # Examples
    #[cfg_attr(feature = "runtime-smol", doc = "```no_run")]
    #[cfg_attr(feature = "runtime-tokio", doc = "```ignore")]
    /// # fn main() -> Result<(), Box<dyn std::error::Error + Send + Sync + 'static>> { smol::block_on(async {
    /// #
    /// use smol::fs::File;
    /// use async_tar::Archive;
    ///
    /// let mut ar = Archive::new(File::open("foo.tar").await?);
    /// ar.unpack("foo").await?;
    /// #
    /// # Ok(()) }) }
    /// ```
    pub async fn unpack<P: AsRef<Path>>(self, dst: P) -> io::Result<()> {
        let mut entries = self.entries()?;
        let mut pinned = Pin::new(&mut entries);
        let dst = dst.as_ref();

        if symlink_metadata(dst).await.is_err() {
            fs::create_dir_all(&dst)
                .await
                .map_err(|e| TarError::new(&format!("failed to create `{}`", dst.display()), e))?;
        }

        // Canonicalizing the dst directory will prepend the path with '\\?\'
        // on windows which will allow windows APIs to treat the path as an
        // extended-length path with a 32,767 character limit. Otherwise all
        // unpacked paths over 260 characters will fail on creation with a
        // NotFound exception.

        let canon_dst = fs_canonicalize(dst).await.ok();
        let dst = canon_dst.as_deref().unwrap_or(dst);

        // Delay any directory entries until the end (they will be created if needed by
        // descendants), to ensure that directory permissions do not interfer with descendant
        // extraction.
        let mut directories = Vec::new();
        // Small files are written in batches, in archive order. Any other entry waits
        // for the batch, so it sees every file before it.
        let mut batch = canon_dst.clone().map(SmallFiles::new);
        let result = async {
            while let Some(entry) = pinned.next().await {
                let mut file =
                    entry.map_err(|e| TarError::new("failed to iterate over archive", e))?;
                if file.header().entry_type() == crate::EntryType::Directory {
                    directories.push(file);
                    continue;
                }
                if let Some(batch) = batch.as_mut() {
                    if let Some(small) = file.read_small_file_in(dst).await? {
                        batch.push(small).await?;
                        continue;
                    }
                    batch.flush().await?;
                }
                file.unpack_in_canonical(dst, canon_dst.as_deref()).await?;
            }
            Ok::<(), io::Error>(())
        }
        .await;
        // The files before a failing entry are still written.
        if let Some(batch) = batch.as_mut() {
            batch.flush().await?;
        }
        result?;
        for mut dir in directories {
            dir.unpack_in_canonical(dst, canon_dst.as_deref()).await?;
        }

        Ok(())
    }
}

/// Small files waiting to be written under a canonical destination.
struct SmallFiles {
    canon_dst: PathBuf,
    files: Vec<SmallFile>,
    size: usize,
}

impl SmallFiles {
    fn new(canon_dst: PathBuf) -> Self {
        Self {
            canon_dst,
            files: Vec::new(),
            size: 0,
        }
    }

    /// Adds `file`, writing the batch once it is full.
    async fn push(&mut self, file: SmallFile) -> io::Result<()> {
        self.size += file.len();
        self.files.push(file);
        if self.files.len() >= MAX_BATCH_FILES || self.size >= MAX_BATCH_BYTES {
            self.flush().await?;
        }
        Ok(())
    }

    /// Writes every waiting file in one blocking call, stopping at the first error.
    async fn flush(&mut self) -> io::Result<()> {
        if self.files.is_empty() {
            return Ok(());
        }
        let files = mem::take(&mut self.files);
        self.size = 0;
        let canon_dst = self.canon_dst.clone();
        crate::unblock(move || {
            files
                .iter()
                .try_for_each(|file| file.unpack_in(&canon_dst).map(drop))
        })
        .await
    }
}

#[derive(Debug, Default)]
struct State {
    next: u64,
    current_header: Option<Header>,
    current_header_pos: usize,
    current_ext: Option<GnuExtSparseHeader>,
    ext_headers: Vec<GnuExtSparseHeader>,
    pax_extensions: Option<Vec<u8>>,
}

/// Stream of `Entry`s.
#[derive(Debug)]
pub struct Entries<R: Read + Unpin> {
    archive: Archive<R>,
    current: State,
    fields: Option<EntryFields<Archive<R>>>,
    // Keeps the bytes of an extension body read before a Pending read.
    extension_body: Vec<u8>,
    gnu_longname: Option<Vec<u8>>,
    gnu_longlink: Option<Vec<u8>>,
    pax_extensions: Option<Vec<u8>>,
    is_v7_archive: Option<bool>,
    is_done: bool,
}

macro_rules! ready_opt_err {
    ($val:expr) => {
        match ready!($val) {
            Some(Ok(val)) => val,
            Some(Err(err)) => return Poll::Ready(Some(Err(err))),
            None => return Poll::Ready(None),
        }
    };
}

macro_rules! ready_err {
    ($val:expr) => {
        match ready!($val) {
            Ok(val) => val,
            Err(err) => return Poll::Ready(Some(Err(err))),
        }
    };
}

impl<R: Read + Unpin> Entries<R> {
    fn poll_next_entry(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<io::Result<Entry<Archive<R>>>>> {
        loop {
            let Self {
                current,
                fields,
                extension_body,
                gnu_longname,
                gnu_longlink,
                archive,
                pax_extensions,
                is_v7_archive,
                ..
            } = &mut *self;
            let State {
                next,
                current_header,
                current_header_pos,
                pax_extensions: current_pax_extensions,
                ..
            } = current;

            let Some(new_fields) = fields.as_mut() else {
                *fields = Some(EntryFields::from(ready_opt_err!(poll_next_raw(
                    archive,
                    next,
                    current_header,
                    current_header_pos,
                    current_pax_extensions.as_deref(),
                    cx
                ))));
                continue;
            };

            let is_recognized_header =
                new_fields.header.as_gnu().is_some() || new_fields.header.as_ustar().is_some();

            // GNU tar, bsdtar and Python apply these headers to the next member even without
            // ustar or GNU magic. This reader would unpack them as files, so it refuses them.
            let entry_type = new_fields.header.entry_type();
            let is_extension = entry_type.is_gnu_longname()
                || entry_type.is_gnu_longlink()
                || entry_type.is_pax_local_extensions()
                || entry_type.is_pax_global_extensions();
            if is_extension && !is_recognized_header {
                return Poll::Ready(Some(Err(other(
                    "an extension header without ustar or GNU magic",
                ))));
            }
            if entry_type.as_byte() == b'X' {
                return Poll::Ready(Some(Err(other(
                    "Solaris extended headers are not supported",
                ))));
            }
            // An archive whose first header has no magic is v7 and has no pax headers.
            let is_v7_archive = *is_v7_archive.get_or_insert(!is_recognized_header);
            let is_pax =
                entry_type.is_pax_local_extensions() || entry_type.is_pax_global_extensions();
            if is_v7_archive && is_pax {
                return Poll::Ready(Some(Err(other("a pax header in a v7 archive"))));
            }
            // An entry type this crate does not read is an error, except a GNU volume label.
            if matches!(entry_type, EntryType::Other(byte) if byte != b'V') {
                return Poll::Ready(Some(Err(other("an entry type async-tar does not read"))));
            }

            if is_recognized_header && new_fields.header.entry_type().is_gnu_longname() {
                if gnu_longname.is_some() {
                    return Poll::Ready(Some(Err(other(
                        "two long name entries describing \
                         the same member",
                    ))));
                }

                ready_err!(Pin::new(new_fields).poll_read_all(cx, extension_body));
                // A GNU long name or link ends in a NUL.
                if extension_body.last() != Some(&0) {
                    return Poll::Ready(Some(Err(other("a GNU long name or link without a NUL"))));
                }
                *gnu_longname = Some(mem::take(extension_body));
                *fields = None;
                continue;
            }

            if is_recognized_header && new_fields.header.entry_type().is_gnu_longlink() {
                if gnu_longlink.is_some() {
                    return Poll::Ready(Some(Err(other(
                        "two long name entries describing \
                         the same member",
                    ))));
                }
                ready_err!(Pin::new(new_fields).poll_read_all(cx, extension_body));
                // A GNU long name or link ends in a NUL.
                if extension_body.last() != Some(&0) {
                    return Poll::Ready(Some(Err(other("a GNU long name or link without a NUL"))));
                }
                *gnu_longlink = Some(mem::take(extension_body));
                *fields = None;
                continue;
            }

            if is_recognized_header && new_fields.header.entry_type().is_pax_local_extensions() {
                if pax_extensions.is_some() {
                    return Poll::Ready(Some(Err(other(
                        "two pax extensions entries describing \
                         the same member",
                    ))));
                }
                ready_err!(Pin::new(new_fields).poll_read_all(cx, extension_body));
                *pax_extensions = Some(mem::take(extension_body));
                *current_pax_extensions = pax_extensions.clone();
                *fields = None;
                continue;
            }

            let is_extension_pending =
                gnu_longname.is_some() || gnu_longlink.is_some() || pax_extensions.is_some();
            if is_extension_pending && new_fields.header.entry_type().is_pax_global_extensions() {
                return Poll::Ready(Some(Err(other(
                    "a pax global header between an extension header and its member",
                ))));
            }

            // A pax global header may not set a size, path or linkpath. Its records stay
            // readable through `Entry::pax_extensions`.
            let is_global = is_recognized_header && entry_type.is_pax_global_extensions();
            if is_global && new_fields.pax_extensions.is_none() {
                ready_err!(Pin::new(&mut *new_fields).poll_read_all(cx, extension_body));
                let records = mem::take(extension_body);
                for record in pax::pax_extensions(&records) {
                    let record = record.map_err(|_e| other("pax extensions invalid"))?;
                    if matches!(record.key_bytes(), b"size" | b"path" | b"linkpath") {
                        return Poll::Ready(Some(Err(other(
                            "a pax global header with a size, path or linkpath",
                        ))));
                    }
                }
                new_fields.pax_extensions = Some(records);
            }

            // A Pending sparse header runs this again, so it keeps what an earlier pass moved.
            if gnu_longname.is_some() {
                new_fields.long_pathname = gnu_longname.take();
            }
            if gnu_longlink.is_some() {
                new_fields.long_linkname = gnu_longlink.take();
            }
            if pax_extensions.is_some() {
                new_fields.pax_extensions = pax_extensions.take();
            }
            // these pax records apply to this entry only; clear the sizing copy
            // so it doesn't leak onto the next entry
            *current_pax_extensions = None;

            // A member takes its extensions from GNU or pax headers, never both.
            let has_gnu_extension =
                new_fields.long_pathname.is_some() || new_fields.long_linkname.is_some();
            if has_gnu_extension && new_fields.pax_extensions.is_some() {
                return Poll::Ready(Some(Err(other(
                    "GNU and pax extension headers describe the same member",
                ))));
            }

            // POSIX makes an empty value delete the header's name, leaving none.
            if new_fields.pax_value(b"path").is_some_and(<[u8]>::is_empty)
                || new_fields
                    .pax_value(b"linkpath")
                    .is_some_and(<[u8]>::is_empty)
            {
                return Poll::Ready(Some(Err(other("an empty pax path or linkpath"))));
            }

            // A pax path or linkpath may not contain a newline.
            let has_newline = |key: &[u8]| {
                new_fields
                    .pax_value(key)
                    .is_some_and(|value| value.contains(&b'\n'))
            };
            if has_newline(b"path") || has_newline(b"linkpath") {
                return Poll::Ready(Some(Err(other("a newline in a pax path or linkpath"))));
            }

            // A name may not start with a drive letter such as `C:`.
            let path = new_fields.path_bytes();
            if matches!(&path[..], [letter, b':', ..] if letter.is_ascii_alphabetic()) {
                return Poll::Ready(Some(Err(other("a name starting with a drive letter"))));
            }

            // A name or link target may not contain a NUL, since a C string ends at one.
            let is_target_nul = new_fields
                .link_name_bytes()
                .is_some_and(|target| target.contains(&0));
            if path.contains(&0) || is_target_nul {
                return Poll::Ready(Some(Err(other("a NUL in a name or link target"))));
            }

            // A link's name may not end in a slash or be `.`.
            let is_link = entry_type.is_symlink() || entry_type.is_hard_link();
            let is_dir_name = path.ends_with(b"/")
                || path
                    .split(|b| *b == b'/')
                    .all(|part| part.is_empty() || part == b".");
            if is_link && is_dir_name {
                return Poll::Ready(Some(Err(other("a link named like a directory"))));
            }

            // A name ending in a slash names a directory, so its member may not carry data.
            if path.ends_with(b"/") && new_fields.size != 0 {
                return Poll::Ready(Some(Err(other(
                    "a name ending in a slash on a member with data",
                ))));
            }

            // A link's target must be UTF-8.
            let is_target_utf8 = new_fields
                .link_name_bytes()
                .is_none_or(|target| str::from_utf8(&target).is_ok());
            if is_link && !is_target_utf8 {
                return Poll::Ready(Some(Err(other("a link target that is not UTF-8"))));
            }

            let State {
                next,
                current_header_pos,
                current_ext,
                ext_headers,
                ..
            } = current;
            ready_err!(poll_parse_sparse_header(
                archive,
                next,
                current_ext,
                current_header_pos,
                ext_headers,
                new_fields,
                cx
            ));

            let Some(fields) = fields.take() else {
                return Poll::Ready(Some(Err(other(
                    "archive entry was taken before it was complete",
                ))));
            };
            return Poll::Ready(Some(Ok(fields.into_entry())));
        }
    }
}

impl<R: Read + Unpin> Stream for Entries<R> {
    type Item = io::Result<Entry<Archive<R>>>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.is_done {
            return Poll::Ready(None);
        }
        let item = ready!(self.as_mut().poll_next_entry(cx));
        self.is_done = !matches!(item, Some(Ok(_)));
        Poll::Ready(item)
    }
}

/// Stream of raw `Entry`s.
#[derive(Debug)]
pub struct RawEntries<R: Read + Unpin> {
    archive: Archive<R>,
    current: (u64, Option<Header>, usize),
    is_done: bool,
}

impl<R: Read + Unpin> Stream for RawEntries<R> {
    type Item = io::Result<Entry<Archive<R>>>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.is_done {
            return Poll::Ready(None);
        }
        let archive = self.archive.clone();
        let (next, current_header, current_header_pos) = &mut self.current;
        let item = ready!(poll_next_raw(
            &archive,
            next,
            current_header,
            current_header_pos,
            None,
            cx
        ));
        self.is_done = !matches!(item, Some(Ok(_)));
        Poll::Ready(item)
    }
}

fn poll_next_raw<R: Read + Unpin>(
    archive: &Archive<R>,
    next: &mut u64,
    current_header: &mut Option<Header>,
    current_header_pos: &mut usize,
    pax_extensions_data: Option<&[u8]>,
    cx: &mut Context<'_>,
) -> Poll<Option<io::Result<Entry<Archive<R>>>>> {
    let mut header_pos = *next;

    // The header being read is parked in `current_header` only while a read is pending.
    let mut header = loop {
        let archive = archive.clone();
        let mut header = match current_header.take() {
            Some(header) => header,
            None => {
                // Seek to the start of the next header in the archive
                let delta = *next - archive.lock()?.pos;
                match ready!(poll_skip(archive.clone(), cx, delta)) {
                    Ok(_) => {}
                    Err(err) => return Poll::Ready(Some(Err(err))),
                }
                *current_header_pos = 0;
                Header::new_old()
            }
        };

        // EOF is an indicator that we are at the end of the archive.
        let read = poll_try_read_all(
            archive.clone(),
            cx,
            header.as_mut_bytes(),
            current_header_pos,
        );
        match read {
            Poll::Pending => {
                *current_header = Some(header);
                return Poll::Pending;
            }
            Poll::Ready(Ok(true)) => {}
            Poll::Ready(Ok(false)) => return Poll::Ready(None),
            Poll::Ready(Err(err)) => return Poll::Ready(Some(Err(err))),
        }

        // If a header is not all zeros, we have another valid header.
        // Otherwise, check if we are ignoring zeros and continue, or break as if this is the
        // end of the archive.
        if !header.as_bytes().iter().all(|i| *i == 0) {
            *next += 512;
            break header;
        }

        if !archive.lock()?.ignore_zeros {
            return Poll::Ready(None);
        }

        *next += 512;
        header_pos = *next;
    };

    // Make sure the checksum is ok
    let sum = header.as_bytes()[..148]
        .iter()
        .chain(&header.as_bytes()[156..])
        .fold(0, |a, b| a + (*b as u32))
        + 8 * 32;
    let cksum = header.cksum()?;
    if sum != cksum {
        return Poll::Ready(Some(Err(other("archive header checksum mismatch"))));
    }

    // A ustar or GNU magic must come with that format's version.
    if header.has_unknown_version() {
        return Poll::Ready(Some(Err(other(
            "archive header has an unknown ustar or GNU version",
        ))));
    }

    let file_pos = *next;

    // when pax extensions are available, the size should come from there.
    let mut size = header.entry_size()?;

    // PAX extension records describe the next *file entry*, not an intermediary
    // extension header. Applying a buffered PAX `size` (or uid/gid) to a GNU
    // longname/longlink (`L`/`K`) or a PAX local/global (`x`/`g`) header would
    // advance the stream cursor by the wrong amount and desync the parse, since
    // those headers' body length must come from their own declared size.
    let entry_type = header.entry_type();
    let is_extension_header = entry_type.is_gnu_longname()
        || entry_type.is_gnu_longlink()
        || entry_type.is_pax_local_extensions()
        || entry_type.is_pax_global_extensions();

    // the size above will be overriden by the pax data if it has a size field.
    // same for uid and gid, which will be overridden in the header itself.
    if let Some(pax_extensions_data) = pax_extensions_data.filter(|_| !is_extension_header) {
        let pax = pax_extensions(pax_extensions_data);
        for extension in pax {
            let extension = extension.map_err(|_e| other("pax extensions invalid"))?;

            // GNU.sparse records are refused. GNU tar and bsdtar expand them into another name
            // and contents, and this reader does not.
            if extension.key_bytes().starts_with(b"GNU.sparse.") {
                return Poll::Ready(Some(Err(other("GNU sparse pax records are not supported"))));
            }

            // ignore keys that aren't parsable as a string at this stage.
            // that isn't relevant to the size/uid/gid processing.
            let Some(key) = extension.key().ok() else {
                continue;
            };

            match key {
                "size" => {
                    let size_str = extension
                        .value()
                        .map_err(|_e| other("failed to parse pax size as string"))?;
                    size = parse_pax_number(size_str)
                        .ok_or_else(|| other("failed to parse pax size"))?;
                }

                "uid" => {
                    let uid_str = extension
                        .value()
                        .map_err(|_e| other("failed to parse pax uid as string"))?;
                    header.set_uid(
                        parse_pax_number(uid_str)
                            .ok_or_else(|| other("failed to parse pax uid"))?,
                    );
                }

                "gid" => {
                    let gid_str = extension
                        .value()
                        .map_err(|_e| other("failed to parse pax gid as string"))?;
                    header.set_gid(
                        parse_pax_number(gid_str)
                            .ok_or_else(|| other("failed to parse pax gid"))?,
                    );
                }

                _ => {
                    continue;
                }
            }
        }
    }

    // These types store no data in POSIX, and readers disagree on what a size on them
    // means, so a nonzero size is refused.
    let is_dataless = matches!(
        entry_type,
        EntryType::Link
            | EntryType::Symlink
            | EntryType::Char
            | EntryType::Block
            | EntryType::Directory
            | EntryType::Fifo
    );
    if is_dataless && size != 0 {
        return Poll::Ready(Some(Err(other(
            "archive header has a size on an entry type without data",
        ))));
    }

    // Sizes beyond i64::MAX are refused, since file offsets are signed 64-bit.
    if i64::try_from(size).is_err() {
        return Poll::Ready(Some(Err(other("archive header size is out of range"))));
    }

    // Extension bodies are read into memory, so their sizes are checked first.
    {
        let mut guard = archive.lock()?;
        let inner = &mut *guard;
        inner.remaining_physical_entries = inner
            .remaining_physical_entries
            .checked_sub(1)
            .ok_or_else(|| other("too many physical entries in the archive"))?;
        if is_extension_header {
            let limit = inner.max_total_extension_size;
            inner.total_extension_size = inner
                .total_extension_size
                .checked_add(size)
                .filter(|&total| limit != 0 && total <= limit)
                .ok_or_else(|| other("archive extensions over their total size limit"))?;
        }
        let is_gnu_extension = entry_type.is_gnu_longname() || entry_type.is_gnu_longlink();
        if is_gnu_extension && size > inner.max_gnu_extension_size {
            return Poll::Ready(Some(Err(other(
                "a GNU long name or link over its size limit",
            ))));
        }
        let is_global = entry_type.is_pax_global_extensions();
        let is_pax_extension = is_global || entry_type.is_pax_local_extensions();
        if is_pax_extension && size > inner.max_pax_extension_size {
            return Poll::Ready(Some(Err(other("a pax header over its size limit"))));
        }
        if is_global {
            let total = inner.global_pax_extensions_size.saturating_add(size);
            if total > inner.max_global_pax_extensions_size {
                return Poll::Ready(Some(Err(other("pax global headers over their size limit"))));
            }
            inner.global_pax_extensions_size = total;
        }
    }

    let data = EntryIo::Data(archive.clone().take(size));

    let ArchiveInner {
        unpack_xattrs,
        preserve_mtime,
        preserve_permissions,
        mask,
        ..
    } = &*archive.lock()?;

    let ret = EntryFields {
        size,
        header_pos,
        file_pos,
        data: VecDeque::from([data]),
        header,
        long_pathname: None,
        long_linkname: None,
        pax_extensions: None,
        unpack_xattrs: *unpack_xattrs,
        preserve_permissions: *preserve_permissions,
        mask: *mask,
        preserve_mtime: *preserve_mtime,
        read_state: None,
    };

    // Store where the next entry is, rounding up by 512 bytes (the size of
    // a header);
    *next = next
        .checked_add(size.next_multiple_of(512))
        .ok_or_else(|| other("archive header size is out of range"))?;

    Poll::Ready(Some(Ok(ret.into_entry())))
}

/// Returns the value of a pax number made of decimal digits without a leading zero.
fn parse_pax_number(value: &str) -> Option<u64> {
    let is_plain = !value.is_empty()
        && value.bytes().all(|b| b.is_ascii_digit())
        && (value == "0" || !value.starts_with('0'));
    if is_plain { value.parse().ok() } else { None }
}

fn poll_parse_sparse_header<R: Read + Unpin>(
    archive: &Archive<R>,
    next: &mut u64,
    current_ext: &mut Option<GnuExtSparseHeader>,
    current_ext_pos: &mut usize,
    ext_headers: &mut Vec<GnuExtSparseHeader>,
    entry: &mut EntryFields<Archive<R>>,
    cx: &mut Context<'_>,
) -> Poll<io::Result<()>> {
    if !entry.header.entry_type().is_gnu_sparse() {
        return Poll::Ready(Ok(()));
    }

    let Some(gnu) = entry.header.as_gnu() else {
        return Poll::Ready(Err(other("sparse entry type listed but not GNU header")));
    };

    let (max_entries, max_blocks) = {
        let inner = archive.lock()?;
        (
            inner.max_sparse_entries,
            inner.max_sparse_continuation_blocks,
        )
    };
    if ext_headers.is_empty() && current_ext.is_none() {
        check_sparse_slots(&gnu.sparse, gnu.is_extended(), max_entries)?;
    }

    // Sparse files are represented internally as a list of blocks that are
    // read. Blocks are either a bunch of 0's or they're data from the
    // underlying archive.
    //
    // Blocks of a sparse file are described by the `GnuSparseHeader`
    // structure, some of which are contained in `GnuHeader` but some of
    // which may also be contained after the first header in further
    // headers.
    //
    // We read off all the blocks here and use the `add_block` function to
    // incrementally add them to the list of I/O block (in `entry.data`).
    // The `add_block` function also validates that each chunk comes after
    // the previous, we don't overrun the end of the file, and each block is
    // aligned to a 512-byte boundary in the archive itself.
    //
    // At the end we verify that the sparse file size (`Header::size`) is
    // the same as the current offset (described by the list of blocks) as
    // well as the amount of data read equals the size of the entry
    // (`Header::entry_size`).
    //
    // Every extension header is read before any block is added, so a Pending
    // read resumes the headers without dropping the blocks of earlier ones.
    while ext_headers
        .last()
        .map_or_else(|| gnu.is_extended(), |ext| ext.is_extended())
    {
        if ext_headers.len() as u64 >= max_blocks {
            return Poll::Ready(Err(other("a GNU sparse map over its size limit")));
        }
        if current_ext.is_none() {
            *current_ext_pos = 0;
        }
        let ext = current_ext.get_or_insert_with(GnuExtSparseHeader::new);
        match ready!(poll_try_read_all(
            archive.clone(),
            cx,
            ext.as_mut_bytes(),
            current_ext_pos,
        )) {
            Ok(true) => {}
            Ok(false) => return Poll::Ready(Err(other("failed to read extension"))),
            Err(err) => return Poll::Ready(Err(err)),
        }
        // Every preceding block had to be full to allow a continuation.
        let used = gnu.sparse.len() + ext_headers.len() * ext.sparse.len();
        check_sparse_slots(&ext.sparse, ext.is_extended(), max_entries - used as u64)?;
        *next += 512;
        ext_headers.extend(current_ext.take());
    }
    let ext_headers = mem::take(ext_headers);
    entry.data.clear();

    let mut cur = 0;
    let mut remaining = entry.size;
    {
        let data = &mut entry.data;
        let reader = archive.clone();
        let size = entry.size;
        let mut add_block = |block: &GnuSparseHeader| -> io::Result<_> {
            if block.is_empty() {
                return Ok(());
            }
            let off = block.offset()?;
            let len = block.length()?;

            if (size - remaining) % 512 != 0 {
                return Err(other(
                    "previous block in sparse file was not \
                     aligned to 512-byte boundary",
                ));
            } else if off < cur {
                return Err(other(
                    "out of order or overlapping sparse \
                     blocks",
                ));
            } else if cur < off {
                let block = io::repeat(0).take((off - cur) as _);
                data.push_back(EntryIo::Pad(block));
            }
            cur = off
                .checked_add(len)
                .ok_or_else(|| other("more bytes listed in sparse file than u64 can hold"))?;
            remaining = remaining.checked_sub(len).ok_or_else(|| {
                other(
                    "sparse file consumed more data than the header \
                     listed",
                )
            })?;
            data.push_back(EntryIo::Data(reader.clone().take(len)));
            Ok(())
        };
        let ext_blocks = ext_headers.iter().flat_map(|ext| &ext.sparse);
        for block in gnu.sparse.iter().chain(ext_blocks) {
            add_block(block)?
        }
    }
    if cur != gnu.real_size()? {
        return Poll::Ready(Err(other(
            "mismatch in sparse file chunks and \
             size in header",
        )));
    }
    entry.size = cur;
    if remaining > 0 {
        return Poll::Ready(Err(other(
            "mismatch in sparse file chunks and \
             entry size in header",
        )));
    }

    Poll::Ready(Ok(()))
}

// Only the last block of a sparse map may have empty slots, all at the end.
fn check_sparse_slots(slots: &[GnuSparseHeader], extended: bool, remaining: u64) -> io::Result<()> {
    let mut ended = false;
    for (index, slot) in slots.iter().enumerate() {
        if slot.is_empty() {
            ended = true;
        } else if ended {
            return Err(other("a GNU sparse map entry after an empty slot"));
        } else if index as u64 >= remaining {
            return Err(other("too many entries in a GNU sparse map"));
        }
    }
    if ended && extended {
        return Err(other("a GNU sparse map extended after an empty slot"));
    }
    Ok(())
}

#[cfg(feature = "runtime-smol")]
impl<R: Read + Unpin> Read for Archive<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        into: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        let mut lock = self.lock()?;
        let mut inner = Pin::new(&mut *lock);
        let r = Pin::new(&mut inner.obj);

        let res = ready!(r.poll_read(cx, into));
        match res {
            Ok(i) => {
                inner.pos += i as u64;
                Poll::Ready(Ok(i))
            }
            Err(err) => Poll::Ready(Err(err)),
        }
    }
}

#[cfg(feature = "runtime-tokio")]
impl<R: Read + Unpin> Read for Archive<R> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        into: &mut io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let mut lock = self.lock()?;
        let mut inner = Pin::new(&mut *lock);
        let r = Pin::new(&mut inner.obj);

        let start = into.filled().len();
        match ready!(r.poll_read(cx, into)) {
            Ok(()) => {
                let diff = into.filled().len() - start;
                inner.pos += diff as u64;
                Poll::Ready(Ok(()))
            }
            Err(err) => Poll::Ready(Err(err)),
        }
    }
}

/// Try to fill the buffer from the reader.
///
/// If the reader reaches its end before filling the buffer at all, returns `false`.
/// Otherwise returns `true`.
#[cfg(feature = "runtime-smol")]
fn poll_try_read_all<R: Read + Unpin>(
    mut source: R,
    cx: &mut Context<'_>,
    buf: &mut [u8],
    pos: &mut usize,
) -> Poll<io::Result<bool>> {
    while let Some(rest) = buf.get_mut(*pos..).filter(|rest| !rest.is_empty()) {
        match ready!(Pin::new(&mut source).poll_read(cx, rest)) {
            Ok(0) => {
                if *pos == 0 {
                    return Poll::Ready(Ok(false));
                }

                return Poll::Ready(Err(other("failed to read entire block")));
            }
            Ok(n) => *pos += n,
            Err(err) => return Poll::Ready(Err(err)),
        }
    }

    *pos = 0;
    Poll::Ready(Ok(true))
}

#[cfg(feature = "runtime-tokio")]
fn poll_try_read_all<R: Read + Unpin>(
    mut source: R,
    cx: &mut Context<'_>,
    buf: &mut [u8],
    pos: &mut usize,
) -> Poll<io::Result<bool>> {
    while let Some(rest) = buf.get_mut(*pos..).filter(|rest| !rest.is_empty()) {
        let mut read_buf = io::ReadBuf::new(rest);
        let start = read_buf.filled().len();
        match ready!(Pin::new(&mut source).poll_read(cx, &mut read_buf)) {
            Ok(()) => {
                let diff = read_buf.filled().len() - start;
                if diff == 0 {
                    if *pos == 0 {
                        return Poll::Ready(Ok(false));
                    }

                    return Poll::Ready(Err(other("failed to read entire block")));
                } else {
                    *pos += diff;
                }
            }
            Err(err) => return Poll::Ready(Err(err)),
        }
    }

    *pos = 0;
    Poll::Ready(Ok(true))
}

/// Skip n bytes on the given source.
#[cfg(feature = "runtime-smol")]
fn poll_skip<R: Read + Unpin>(
    mut source: R,
    cx: &mut Context<'_>,
    mut amt: u64,
) -> Poll<io::Result<()>> {
    let mut buf = [0u8; 4096 * 8];
    while amt > 0 {
        let mut limited = (&mut source).take(amt);
        match ready!(Pin::new(&mut limited).poll_read(cx, &mut buf)) {
            Ok(0) => {
                return Poll::Ready(Err(other("unexpected EOF during skip")));
            }
            Ok(n) => {
                amt -= n as u64;
            }
            Err(err) => return Poll::Ready(Err(err)),
        }
    }

    Poll::Ready(Ok(()))
}

/// Skip n bytes on the given source.
#[cfg(feature = "runtime-tokio")]
fn poll_skip<R: Read + Unpin>(
    mut source: R,
    cx: &mut Context<'_>,
    mut amt: u64,
) -> Poll<io::Result<()>> {
    // The skipped bytes are never read, so the buffer is left uninitialized.
    let mut buf = [MaybeUninit::<u8>::uninit(); 4096 * 8];
    while amt > 0 {
        let n = amt.min(buf.len() as u64) as usize;
        let mut whole = io::ReadBuf::uninit(&mut buf);
        let mut read_buf = whole.take(n);
        let start = read_buf.filled().len();
        match ready!(Pin::new(&mut source).poll_read(cx, &mut read_buf)) {
            Ok(()) => {
                let diff = read_buf.filled().len() - start;
                if diff == 0 {
                    return Poll::Ready(Err(other("unexpected EOF during skip")));
                } else {
                    amt -= diff as u64;
                }
            }
            Err(err) => return Poll::Ready(Err(err)),
        }
    }

    Poll::Ready(Ok(()))
}

#[cfg(test)]
mod tests {
    use super::*;

    assert_impl_all!(fs::File: Send, Sync);
    assert_impl_all!(Entries<fs::File>: Send, Sync);
    assert_impl_all!(Archive<fs::File>: Send, Sync);
    assert_impl_all!(Entry<Archive<fs::File>>: Send, Sync);
}
