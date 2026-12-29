//! Tests for reading, writing and unpacking archives.

use std::{
    array, fs as std_fs,
    future::poll_fn,
    iter::repeat_n,
    path::{Path, PathBuf},
    pin::{Pin, pin},
    str,
    task::{Context, Poll},
    time::{Duration, UNIX_EPOCH},
};

use async_tar::{
    Archive, ArchiveBuilder, Builder, EntryType, GnuExtSparseHeader, GnuSparseHeader, Header,
};
#[cfg(feature = "runtime-smol")]
use smol::{
    fs::{self, File},
    io::{self, AsyncRead as Read, AsyncReadExt, AsyncWrite as Write, AsyncWriteExt},
    stream::StreamExt,
};
use tempfile::{Builder as TempBuilder, TempDir};
#[cfg(feature = "runtime-tokio")]
use tokio::{
    fs::{self, File},
    io::{self, AsyncRead as Read, AsyncReadExt, AsyncWrite as Write, AsyncWriteExt},
};
#[cfg(feature = "runtime-tokio")]
use tokio_stream::StreamExt;

macro_rules! t {
    ($e:expr) => {
        match $e {
            Ok(v) => v,
            Err(e) => panic!("{} returned {}", stringify!($e), e),
        }
    };
}

macro_rules! tar {
    ($e:expr) => {
        &include_bytes!(concat!("archives/", $e))[..]
    };
}

/// Helper to create a file and write contents, ensuring data is synced to disk.
/// This is necessary for tokio where metadata isn't updated until sync.
async fn create_file_with_contents(path: impl AsRef<Path>, contents: &[u8]) -> io::Result<()> {
    let mut file = File::create(path.as_ref()).await?;
    file.write_all(contents).await?;
    file.sync_all().await?;
    Ok(())
}

mod header;

/// test that we can concatenate the simple.tar archive and extract the same entries twice when we
/// use the ignore_zeros option.
#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn simple_concat() {
    let bytes = tar!("simple.tar");
    let mut archive_bytes = Vec::new();
    archive_bytes.extend(bytes);

    let original_names: Vec<String> = decode_names(Archive::new(&archive_bytes[..])).await;
    let expected: Vec<&str> = original_names.iter().map(|n| n.as_str()).collect();

    // concat two archives (with null in-between);
    archive_bytes.extend(bytes);

    // test now that when we read the archive, it stops processing at the first zero header.
    let actual = decode_names(Archive::new(&archive_bytes[..])).await;
    assert_eq!(expected, actual);

    // extend expected by itself.
    let expected: Vec<&str> = {
        let mut o = Vec::new();
        o.extend(&expected);
        o.extend(&expected);
        o
    };

    let builder = ArchiveBuilder::new(&archive_bytes[..]).set_ignore_zeros(true);
    let ar = builder.build();

    let actual = decode_names(ar).await;
    assert_eq!(expected, actual);

    async fn decode_names<R>(ar: Archive<R>) -> Vec<String>
    where
        R: Read + Unpin + Sync + Send,
    {
        let mut names = Vec::new();
        let mut entries = t!(ar.entries());

        while let Some(entry) = entries.next().await {
            let e = t!(entry);
            names.push(t!(str::from_utf8(&e.path_bytes())).to_string());
        }

        names
    }
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn header_impls() {
    let ar = Archive::new(tar!("simple.tar"));
    let hn = Header::new_old();
    let hnb = hn.as_bytes();
    let mut entries = t!(ar.entries());
    while let Some(file) = entries.next().await {
        let file = t!(file);
        let h1 = file.header();
        let h1b = h1.as_bytes();
        let h2 = h1.clone();
        let h2b = h2.as_bytes();
        assert!(h1b[..] == h2b[..] && h2b[..] != hnb[..])
    }
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn header_impls_missing_last_header() {
    let ar = Archive::new(tar!("simple_missing_last_header.tar"));
    let hn = Header::new_old();
    let hnb = hn.as_bytes();
    let mut entries = t!(ar.entries());

    while let Some(file) = entries.next().await {
        let file = t!(file);
        let h1 = file.header();
        let h1b = h1.as_bytes();
        let h2 = h1.clone();
        let h2b = h2.as_bytes();
        assert!(h1b[..] == h2b[..] && h2b[..] != hnb[..])
    }
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn reading_files() {
    let rdr = tar!("reading_files.tar");
    let ar = Archive::new(rdr);
    let mut entries = t!(ar.entries());

    let mut a = t!(entries.next().await.unwrap());
    assert_eq!(&*a.header().path_bytes(), b"a");
    let mut s = String::new();
    t!(a.read_to_string(&mut s).await);
    assert_eq!(s, "a\na\na\na\na\na\na\na\na\na\na\n");

    let mut b = t!(entries.next().await.unwrap());
    assert_eq!(&*b.header().path_bytes(), b"b");
    s.clear();
    t!(b.read_to_string(&mut s).await);
    assert_eq!(s, "b\nb\nb\nb\nb\nb\nb\nb\nb\nb\nb\n");

    assert!(entries.next().await.is_none());
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn writing_files() {
    let mut ar = Builder::new(Vec::new());
    let td = t!(TempBuilder::new().prefix("async-tar").tempdir());

    let path = td.path().join("test");
    t!(create_file_with_contents(&path, b"test").await);

    t!(ar
        .append_file("test2", &mut t!(File::open(&path).await))
        .await);

    let data = t!(ar.into_inner().await);
    let ar = Archive::new(&data[..]);
    let mut entries = t!(ar.entries());
    let mut f = t!(entries.next().await.unwrap());

    assert_eq!(&*f.header().path_bytes(), b"test2");
    assert_eq!(f.header().size().unwrap(), 4);
    let mut s = String::new();
    t!(f.read_to_string(&mut s).await);
    assert_eq!(s, "test");

    assert!(entries.next().await.is_none());
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn large_filename() {
    let mut ar = Builder::new(Vec::new());
    let td = t!(TempBuilder::new().prefix("async-tar").tempdir());

    let path = td.path().join("test");
    t!(create_file_with_contents(&path, b"test").await);

    let filename = format!("{}file", "abcd/".repeat(50));
    let mut header = Header::new_ustar();
    header.set_path(&filename).unwrap();
    header.set_metadata(&t!(fs::metadata(&path).await));
    header.set_cksum();
    t!(ar.append(&header, &b"test"[..]).await);
    let too_long = "abcd".repeat(200);
    t!(ar
        .append_file(&too_long, &mut t!(File::open(&path).await))
        .await);
    t!(ar.append_data(&mut header, &too_long, &b"test"[..]).await);

    let rd = t!(ar.into_inner().await);
    let ar = Archive::new(&rd[..]);
    let mut entries = t!(ar.entries());

    // The short entry added with `append`
    let mut f = entries.next().await.unwrap().unwrap();
    assert_eq!(&*f.header().path_bytes(), filename.as_bytes());
    assert_eq!(f.header().size().unwrap(), 4);
    let mut s = String::new();
    t!(f.read_to_string(&mut s).await);
    assert_eq!(s, "test");

    // The long entry added with `append_file`
    let mut f = entries.next().await.unwrap().unwrap();
    assert_eq!(&*f.path_bytes(), too_long.as_bytes());
    assert_eq!(f.header().size().unwrap(), 4);
    let mut s = String::new();
    t!(f.read_to_string(&mut s).await);
    assert_eq!(s, "test");

    // The long entry added with `append_data`
    let mut f = entries.next().await.unwrap().unwrap();
    assert!(f.header().path_bytes().len() < too_long.len());
    assert_eq!(&*f.path_bytes(), too_long.as_bytes());
    assert_eq!(f.header().size().unwrap(), 4);
    let mut s = String::new();
    t!(f.read_to_string(&mut s).await);
    assert_eq!(s, "test");

    assert!(entries.next().await.is_none());
}

// This test checks very particular scenario where path component
// starting with ".." of a long path gets split at 100-byte mark
// so that ".." goes into header and gets interpreted as parent dir
// (and rejected) .
#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn large_filename_with_dot_dot_at_100_byte_mark() {
    let mut ar = Builder::new(Vec::new());

    let mut header = Header::new_gnu();
    header.set_cksum();
    header.set_mode(0o644);
    header.set_size(4);

    let mut long_name_with_dot_dot = "tdir/".repeat(19);
    long_name_with_dot_dot.push_str("tt/..file");

    t!(ar
        .append_data(&mut header, &long_name_with_dot_dot, &b"test"[..])
        .await);

    let rd = t!(ar.into_inner().await);
    let ar = Archive::new(&rd[..]);
    let mut entries = t!(ar.entries());

    let mut f = entries.next().await.unwrap().unwrap();
    assert_eq!(&*f.path_bytes(), long_name_with_dot_dot.as_bytes());
    assert_eq!(f.header().size().unwrap(), 4);
    let mut s = String::new();
    t!(f.read_to_string(&mut s).await);
    assert_eq!(s, "test");
    assert!(entries.next().await.is_none());
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn reading_entries() {
    let rdr = tar!("reading_files.tar");
    let ar = Archive::new(rdr);
    let mut entries = t!(ar.entries());
    let mut a = t!(entries.next().await.unwrap());
    assert_eq!(&*a.header().path_bytes(), b"a");
    let mut s = String::new();
    t!(a.read_to_string(&mut s).await);
    assert_eq!(s, "a\na\na\na\na\na\na\na\na\na\na\n");
    s.clear();
    t!(a.read_to_string(&mut s).await);
    assert_eq!(s, "");
    let mut b = t!(entries.next().await.unwrap());

    assert_eq!(&*b.header().path_bytes(), b"b");
    s.clear();
    t!(b.read_to_string(&mut s).await);
    assert_eq!(s, "b\nb\nb\nb\nb\nb\nb\nb\nb\nb\nb\n");
    assert!(entries.next().await.is_none());
}

async fn check_dirtree(td: &TempDir) {
    let dir_a = td.path().join("a");
    let dir_b = td.path().join("a/b");
    let file_c = td.path().join("a/c");
    assert!(
        fs::metadata(&dir_a)
            .await
            .map(|m| m.is_dir())
            .unwrap_or(false)
    );
    assert!(
        fs::metadata(&dir_b)
            .await
            .map(|m| m.is_dir())
            .unwrap_or(false)
    );
    assert!(
        fs::metadata(&file_c)
            .await
            .map(|m| m.is_file())
            .unwrap_or(false)
    );
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn extracting_directories() {
    let td = t!(TempBuilder::new().prefix("async-tar").tempdir());
    let rdr = tar!("directory.tar");
    let ar = Archive::new(rdr);
    t!(ar.unpack(td.path()).await);
    check_dirtree(&td).await;
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
#[cfg(all(unix, feature = "xattr"))]
async fn xattrs() {
    // If /tmp is a tmpfs, xattr will fail
    // The xattr crate's unit tests also use /var/tmp for this reason
    let td = t!(TempBuilder::new()
        .prefix("async-tar")
        .tempdir_in("/var/tmp"));
    let rdr = tar!("xattrs.tar");
    let builder = ArchiveBuilder::new(rdr).set_unpack_xattrs(true);
    let ar = builder.build();
    t!(ar.unpack(td.path()).await);

    let val = xattr::get(td.path().join("a/b"), "user.pax.flags").unwrap();
    assert_eq!(val.unwrap(), b"epm");
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
#[cfg(all(unix, feature = "xattr"))]
async fn no_xattrs() {
    // If /tmp is a tmpfs, xattr will fail
    // The xattr crate's unit tests also use /var/tmp for this reason
    let td = t!(TempBuilder::new()
        .prefix("async-tar")
        .tempdir_in("/var/tmp"));
    let rdr = tar!("xattrs.tar");
    let builder = ArchiveBuilder::new(rdr).set_unpack_xattrs(false);
    let ar = builder.build();
    t!(ar.unpack(td.path()).await);

    assert_eq!(
        xattr::get(td.path().join("a/b"), "user.pax.flags").unwrap(),
        None
    );
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn writing_and_extracting_directories() {
    let td = t!(TempBuilder::new().prefix("async-tar").tempdir());

    let mut ar = Builder::new(Vec::new());
    let tmppath = td.path().join("tmpfile");
    t!(create_file_with_contents(&tmppath, b"c").await);
    t!(ar.append_dir("a", ".").await);
    t!(ar.append_dir("a/b", ".").await);
    t!(ar
        .append_file("a/c", &mut t!(File::open(&tmppath).await))
        .await);
    t!(ar.finish().await);

    let rdr = t!(ar.into_inner().await);
    let ar = Archive::new(&rdr[..]);
    t!(ar.unpack(td.path()).await);
    check_dirtree(&td).await;
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn writing_directories_recursively() {
    let td = t!(TempBuilder::new().prefix("async-tar").tempdir());

    let base_dir = td.path().join("base");
    t!(fs::create_dir(&base_dir).await);
    t!(t!(File::create(base_dir.join("file1")).await)
        .write_all(b"file1")
        .await);
    let sub_dir = base_dir.join("sub");
    t!(fs::create_dir(&sub_dir).await);
    t!(t!(File::create(sub_dir.join("file2")).await)
        .write_all(b"file2")
        .await);

    let mut ar = Builder::new(Vec::new());
    t!(ar.append_dir_all("foobar", base_dir).await);
    let data = t!(ar.into_inner().await);

    let ar = Archive::new(&data[..]);
    t!(ar.unpack(td.path()).await);
    let base_dir = td.path().join("foobar");
    assert!(
        fs::metadata(&base_dir)
            .await
            .map(|m| m.is_dir())
            .unwrap_or(false)
    );
    let file1_path = base_dir.join("file1");
    assert!(
        fs::metadata(&file1_path)
            .await
            .map(|m| m.is_file())
            .unwrap_or(false)
    );
    let sub_dir = base_dir.join("sub");
    assert!(
        fs::metadata(&sub_dir)
            .await
            .map(|m| m.is_dir())
            .unwrap_or(false)
    );
    let file2_path = sub_dir.join("file2");
    assert!(
        fs::metadata(&file2_path)
            .await
            .map(|m| m.is_file())
            .unwrap_or(false)
    );
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn append_dir_all_blank_dest() {
    let td = t!(TempBuilder::new().prefix("async-tar").tempdir());

    let base_dir = td.path().join("base");
    t!(fs::create_dir(&base_dir).await);
    t!(t!(File::create(base_dir.join("file1")).await)
        .write_all(b"file1")
        .await);
    let sub_dir = base_dir.join("sub");
    t!(fs::create_dir(&sub_dir).await);
    t!(t!(File::create(sub_dir.join("file2")).await)
        .write_all(b"file2")
        .await);

    let mut ar = Builder::new(Vec::new());
    t!(ar.append_dir_all("", base_dir).await);
    let data = t!(ar.into_inner().await);

    let ar = Archive::new(&data[..]);
    t!(ar.unpack(td.path()).await);
    let base_dir = td.path();
    assert!(
        fs::metadata(&base_dir)
            .await
            .map(|m| m.is_dir())
            .unwrap_or(false)
    );
    let file1_path = base_dir.join("file1");
    assert!(
        fs::metadata(&file1_path)
            .await
            .map(|m| m.is_file())
            .unwrap_or(false)
    );
    let sub_dir = base_dir.join("sub");
    assert!(
        fs::metadata(&sub_dir)
            .await
            .map(|m| m.is_dir())
            .unwrap_or(false)
    );
    let file2_path = sub_dir.join("file2");
    assert!(
        fs::metadata(&file2_path)
            .await
            .map(|m| m.is_file())
            .unwrap_or(false)
    );
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn append_dir_all_does_not_work_on_non_directory() {
    let td = t!(TempBuilder::new().prefix("async-tar").tempdir());
    let path = td.path().join("test");
    t!(t!(File::create(&path).await).write_all(b"test").await);

    let mut ar = Builder::new(Vec::new());
    let result = ar.append_dir_all("test", path).await;
    assert!(result.is_err());
    // Must finalize even after error (required for tokio runtime)
    t!(ar.finish().await);
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn extracting_duplicate_dirs() {
    let td = t!(TempBuilder::new().prefix("async-tar").tempdir());
    let rdr = tar!("duplicate_dirs.tar");
    let ar = Archive::new(rdr);
    t!(ar.unpack(td.path()).await);

    let some_dir = td.path().join("some_dir");
    assert!(
        fs::metadata(&some_dir)
            .await
            .map(|m| m.is_dir())
            .unwrap_or(false)
    );
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn unpack_old_style_bsd_dir() {
    let td = t!(TempBuilder::new().prefix("async-tar").tempdir());

    let mut ar = Builder::new(Vec::new());

    let mut header = Header::new_old();
    header.set_entry_type(EntryType::Regular);
    t!(header.set_path("testdir/"));
    header.set_size(0);
    header.set_cksum();
    t!(ar.append(&header, &mut io::empty()).await);

    // Extracting
    let rdr = t!(ar.into_inner().await);
    let ar = Archive::new(&rdr[..]);
    t!(ar.clone().unpack(td.path()).await);

    // Iterating
    let rdr = ar.into_inner().map_err(|_| ()).unwrap();
    let ar = Archive::new(rdr);
    assert!(t!(ar.entries()).all(|fr| fr.is_ok()).await);

    assert!(td.path().join("testdir").is_dir());
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn handling_incorrect_file_size() {
    let td = t!(TempBuilder::new().prefix("async-tar").tempdir());

    let path = td.path().join("tmpfile");
    t!(File::create(&path).await);
    let mut file = t!(File::open(&path).await);
    let mut header = Header::new_old();
    t!(header.set_path("somepath"));
    header.set_metadata(&t!(file.metadata().await));
    header.set_size(2048); // past the end of file null blocks
    header.set_cksum();
    let mut ar = Builder::new(Vec::new());
    assert!(ar.append(&header, &mut file).await.is_err());

    // Extracting
    let mut rdr = header.as_bytes().to_vec();
    rdr.extend([0; 1024]);
    println!("extracting");
    let ar = Archive::new(&rdr[..]);
    assert!(ar.clone().unpack(td.path()).await.is_err());

    // Iterating
    let _ = ar.into_inner().map_err(|_| ()).unwrap();
    println!("iterating");
    let ar = Archive::new(&rdr[..]);
    assert!(t!(ar.entries()).any(|fr| fr.is_err()).await);
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn extracting_malicious_tarball() {
    let td = t!(TempBuilder::new().prefix("async-tar").tempdir());

    let mut evil_tar = Vec::new();

    {
        let mut a = Builder::new(&mut evil_tar);
        async fn append<R: Write + Unpin + Send + Sync>(a: &mut Builder<R>, path: &'static str) {
            let mut header = Header::new_gnu();
            assert!(header.set_path(path).is_err(), "was ok: {:?}", path);
            {
                let h = header.as_gnu_mut().unwrap();
                for (a, b) in h.name.iter_mut().zip(path.as_bytes()) {
                    *a = *b;
                }
            }
            // A name ending in a slash may not carry data.
            let size = u64::from(!path.ends_with('/'));
            header.set_size(size);
            header.set_cksum();
            t!(a.append(&header, io::repeat(1).take(size)).await);
        }

        append(&mut a, "/tmp/abs_evil.txt").await;
        append(&mut a, "//tmp/abs_evil2.txt").await;
        append(&mut a, "///tmp/abs_evil3.txt").await;
        append(&mut a, "/./tmp/abs_evil4.txt").await;
        append(&mut a, "//./tmp/abs_evil5.txt").await;
        append(&mut a, "///./tmp/abs_evil6.txt").await;
        append(&mut a, "/../tmp/rel_evil.txt").await;
        append(&mut a, "../rel_evil2.txt").await;
        append(&mut a, "./../rel_evil3.txt").await;
        append(&mut a, "some/../../rel_evil4.txt").await;
        append(&mut a, "").await;
        append(&mut a, "././//./..").await;
        append(&mut a, "..").await;
        append(&mut a, "/////////..").await;
        append(&mut a, "/////////").await;
        t!(a.finish().await);
    }

    let ar = Archive::new(&evil_tar[..]);
    t!(ar.unpack(td.path()).await);

    assert!(fs::metadata("/tmp/abs_evil.txt").await.is_err());
    assert!(fs::metadata("/tmp/abs_evil.txt2").await.is_err());
    assert!(fs::metadata("/tmp/abs_evil.txt3").await.is_err());
    assert!(fs::metadata("/tmp/abs_evil.txt4").await.is_err());
    assert!(fs::metadata("/tmp/abs_evil.txt5").await.is_err());
    assert!(fs::metadata("/tmp/abs_evil.txt6").await.is_err());
    assert!(fs::metadata("/tmp/rel_evil.txt").await.is_err());
    assert!(fs::metadata("/tmp/rel_evil.txt").await.is_err());
    assert!(
        fs::metadata(td.path().join("../tmp/rel_evil.txt"))
            .await
            .is_err()
    );
    assert!(
        fs::metadata(td.path().join("../rel_evil2.txt"))
            .await
            .is_err()
    );
    assert!(
        fs::metadata(td.path().join("../rel_evil3.txt"))
            .await
            .is_err()
    );
    assert!(
        fs::metadata(td.path().join("../rel_evil4.txt"))
            .await
            .is_err()
    );

    // The `some` subdirectory should not be created because the only
    // filename that references this has '..'.
    assert!(fs::metadata(td.path().join("some")).await.is_err());

    // The `tmp` subdirectory should be created and within this
    // subdirectory, there should be files named `abs_evil.txt` through
    // `abs_evil6.txt`.
    let tmp_root = td.path().join("tmp");

    assert!(
        fs::metadata(&tmp_root)
            .await
            .map(|m| m.is_dir())
            .unwrap_or(false)
    );

    let mut entries = fs::read_dir(&tmp_root).await.unwrap();
    #[cfg(feature = "runtime-smol")]
    {
        while let Some(entry) = entries.next().await {
            let entry = entry.unwrap();
            println!("- {:?}", entry.file_name());
        }
    }
    #[cfg(feature = "runtime-tokio")]
    {
        while let Some(entry) = entries.next_entry().await.unwrap() {
            println!("- {:?}", entry.file_name());
        }
    }

    assert!(
        fs::metadata(tmp_root.join("abs_evil.txt"))
            .await
            .map(|m| m.is_file())
            .unwrap_or(false)
    );

    // not present due to // being interpreted differently on windows
    #[cfg(not(target_os = "windows"))]
    assert!(
        fs::metadata(tmp_root.join("abs_evil2.txt"))
            .await
            .map(|m| m.is_file())
            .unwrap_or(false)
    );
    assert!(
        fs::metadata(tmp_root.join("abs_evil3.txt"))
            .await
            .map(|m| m.is_file())
            .unwrap_or(false)
    );
    assert!(
        fs::metadata(tmp_root.join("abs_evil4.txt"))
            .await
            .map(|m| m.is_file())
            .unwrap_or(false)
    );

    // not present due to // being interpreted differently on windows
    #[cfg(not(target_os = "windows"))]
    assert!(
        fs::metadata(tmp_root.join("abs_evil5.txt"))
            .await
            .map(|m| m.is_file())
            .unwrap_or(false)
    );
    assert!(
        fs::metadata(tmp_root.join("abs_evil6.txt"))
            .await
            .map(|m| m.is_file())
            .unwrap_or(false)
    );
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn octal_spaces() {
    let rdr = tar!("spaces.tar");
    let ar = Archive::new(rdr);

    let entry = ar.entries().unwrap().next().await.unwrap().unwrap();
    assert_eq!(entry.header().mode().unwrap() & 0o777, 0o777);
    assert_eq!(entry.header().uid().unwrap(), 0);
    assert_eq!(entry.header().gid().unwrap(), 0);
    assert_eq!(entry.header().size().unwrap(), 2);
    assert_eq!(entry.header().mtime().unwrap(), 0o12_440_016_664);
    assert_eq!(entry.header().cksum().unwrap(), 0o4253);
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn extracting_malformed_tar_null_blocks() {
    let td = t!(TempBuilder::new().prefix("async-tar").tempdir());

    let mut ar = Builder::new(Vec::new());

    let path1 = td.path().join("tmpfile1");
    let path2 = td.path().join("tmpfile2");
    t!(File::create(&path1).await);
    t!(File::create(&path2).await);
    t!(ar
        .append_file("tmpfile1", &mut t!(File::open(&path1).await))
        .await);
    let mut data = t!(ar.into_inner().await);
    let amt = data.len();
    data.truncate(amt - 512);
    let mut ar = Builder::new(data);
    t!(ar
        .append_file("tmpfile2", &mut t!(File::open(&path2).await))
        .await);
    t!(ar.finish().await);

    let data = t!(ar.into_inner().await);
    let ar = Archive::new(&data[..]);
    assert!(ar.unpack(td.path()).await.is_ok());
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn empty_filename() {
    let td = t!(TempBuilder::new().prefix("async-tar").tempdir());
    let rdr = tar!("empty_filename.tar");
    let ar = Archive::new(rdr);
    assert!(ar.unpack(td.path()).await.is_ok());
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn file_times() {
    let td = t!(TempBuilder::new().prefix("async-tar").tempdir());
    let rdr = tar!("file_times.tar");
    let ar = Archive::new(rdr);
    t!(ar.unpack(td.path()).await);

    let meta = fs::metadata(td.path().join("a")).await.unwrap();
    let expected = UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    assert_eq!(t!(meta.modified()), expected);
    assert_eq!(t!(meta.accessed()), expected);
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn backslash_treated_well() {
    // Insert a file into an archive with a backslash
    let td = t!(TempBuilder::new().prefix("async-tar").tempdir());
    let mut ar = Builder::new(Vec::<u8>::new());
    t!(ar.append_dir("foo\\bar", td.path()).await);
    let data = t!(ar.into_inner().await);
    let ar = Archive::new(&data[..]);
    let mut entries = t!(ar.entries());
    let f = t!(entries.next().await.unwrap());
    if cfg!(unix) {
        assert_eq!(t!(f.header().path()).to_str(), Some("foo\\bar"));
    } else {
        assert_eq!(t!(f.header().path()).to_str(), Some("foo/bar"));
    }

    // Unpack an archive with a backslash in the name
    let mut ar = Builder::new(Vec::<u8>::new());
    let mut header = Header::new_gnu();
    header.set_metadata(&t!(fs::metadata(td.path()).await));
    header.set_size(0);
    for (a, b) in header.as_old_mut().name.iter_mut().zip(b"foo\\bar\x00") {
        *a = *b;
    }
    header.set_cksum();
    t!(ar.append(&header, &mut io::empty()).await);
    let data = t!(ar.into_inner().await);
    let ar = Archive::new(&data[..]);
    let f = t!(t!(ar.entries()).next().await.unwrap());
    assert_eq!(t!(f.header().path()).to_str(), Some("foo\\bar"));

    let ar = Archive::new(&data[..]);
    t!(ar.unpack(td.path()).await);
    assert!(fs::metadata(td.path().join("foo\\bar")).await.is_ok());
}

#[cfg(unix)]
#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn nul_bytes_in_path() {
    use std::{ffi::OsStr, os::unix::prelude::*};

    let nul_path = OsStr::from_bytes(b"foo\0");
    let td = t!(TempBuilder::new().prefix("async-tar").tempdir());
    let mut ar = Builder::new(Vec::<u8>::new());
    let err = ar.append_dir(nul_path, td.path()).await.unwrap_err();
    assert!(err.to_string().contains("contains a nul byte"));
    // Must finalize even after error (required for tokio runtime)
    t!(ar.finish().await);
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn links() {
    let ar = Archive::new(tar!("link.tar"));
    let mut entries = t!(ar.entries());
    let link = t!(entries.next().await.unwrap());
    assert_eq!(
        t!(link.header().link_name()).as_ref().map(|p| &**p),
        Some(Path::new("file"))
    );
    let other = t!(entries.next().await.unwrap());
    assert!(t!(other.header().link_name()).is_none());
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
#[cfg(unix)] // making symlinks on windows is hard
async fn unpack_links() {
    let td = t!(TempBuilder::new().prefix("async-tar").tempdir());
    let ar = Archive::new(tar!("link.tar"));
    t!(ar.unpack(td.path()).await);

    let md = t!(fs::symlink_metadata(td.path().join("lnk")).await);
    assert!(md.file_type().is_symlink());
    assert_eq!(
        &*t!(fs::read_link(td.path().join("lnk")).await),
        Path::new("file")
    );
    t!(File::open(td.path().join("lnk")).await);
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn pax_simple() {
    let ar = Archive::new(tar!("pax.tar"));
    let mut entries = t!(ar.entries());

    let mut first = t!(entries.next().await.unwrap());
    let mut attributes = t!(first.pax_extensions().await).unwrap();
    let first = t!(attributes.next().unwrap());
    let second = t!(attributes.next().unwrap());
    let third = t!(attributes.next().unwrap());
    assert!(attributes.next().is_none());

    assert_eq!(first.key(), Ok("mtime"));
    assert_eq!(first.value(), Ok("1453146164.953123768"));
    assert_eq!(second.key(), Ok("atime"));
    assert_eq!(second.value(), Ok("1453251915.24892486"));
    assert_eq!(third.key(), Ok("ctime"));
    assert_eq!(third.value(), Ok("1453146164.953123768"));
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn pax_path() {
    let ar = Archive::new(tar!("pax2.tar"));
    let mut entries = t!(ar.entries());

    let first = t!(entries.next().await.unwrap());
    assert!(first.path().unwrap().ends_with("aaaaaaaaaaaaaaa"));
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn pax_precedence() {
    let ar = Archive::new(tar!("pax-header-precedence.tar"));
    let mut entries = t!(ar.entries());

    let first = t!(entries.next().await.unwrap());
    assert!(first.path().unwrap().ends_with("normal.txt"));

    let second = t!(entries.next().await.unwrap());
    assert!(second.path().unwrap().ends_with("blob.bin"));

    let third = t!(entries.next().await.unwrap());
    assert!(third.path().unwrap().ends_with("marker.txt"));

    assert!(entries.next().await.is_none());
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn long_name_trailing_nul() {
    let mut b = Builder::new(Vec::<u8>::new());

    let mut h = Header::new_gnu();
    t!(h.set_path("././@LongLink"));
    h.set_size(4);
    h.set_entry_type(EntryType::new(b'L'));
    h.set_cksum();
    t!(b.append(&h, "foo\0".as_bytes()).await);
    let mut h = Header::new_gnu();

    t!(h.set_path("bar"));
    h.set_size(6);
    h.set_entry_type(EntryType::file());
    h.set_cksum();
    t!(b.append(&h, b"foobar" as &[u8]).await);

    let contents = t!(b.into_inner().await);
    let a = Archive::new(&contents[..]);

    let e = t!(t!(a.entries()).next().await.unwrap());
    assert_eq!(&*e.path_bytes(), b"foo");
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn long_linkname_trailing_nul() {
    let mut b = Builder::new(Vec::<u8>::new());

    let mut h = Header::new_gnu();
    t!(h.set_path("././@LongLink"));
    h.set_size(4);
    h.set_entry_type(EntryType::new(b'K'));
    h.set_cksum();
    t!(b.append(&h, "foo\0".as_bytes()).await);
    let mut h = Header::new_gnu();

    t!(h.set_path("bar"));
    h.set_size(6);
    h.set_entry_type(EntryType::file());
    h.set_cksum();
    t!(b.append(&h, b"foobar" as &[u8]).await);

    let contents = t!(b.into_inner().await);
    let a = Archive::new(&contents[..]);

    let e = t!(t!(a.entries()).next().await.unwrap());
    assert_eq!(&*e.link_name_bytes().unwrap(), b"foo");
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn encoded_long_name_has_trailing_nul() {
    let td = t!(TempBuilder::new().prefix("async-tar").tempdir());
    let path = td.path().join("foo");
    t!(create_file_with_contents(&path, b"test").await);

    let mut b = Builder::new(Vec::<u8>::new());
    let long = "abcd".repeat(200);

    t!(b.append_file(&long, &mut t!(File::open(&path).await)).await);

    let contents = t!(b.into_inner().await);
    let a = Archive::new(&contents[..]);

    let mut e = t!(t!(a.entries_raw()).next().await.unwrap());
    let mut name = Vec::new();
    t!(e.read_to_end(&mut name).await);
    assert_eq!(name[name.len() - 1], 0);

    let header_name = &e.header().as_gnu().unwrap().name;
    assert!(header_name.starts_with(b"././@LongLink\x00"));
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn reading_sparse() {
    let rdr = tar!("sparse.tar");
    let ar = Archive::new(rdr);
    let mut entries = t!(ar.entries());

    let mut a = t!(entries.next().await.unwrap());
    let mut s = Vec::new();
    assert_eq!(&*a.header().path_bytes(), b"sparse_begin.txt");
    t!(a.read_to_end(&mut s).await);
    assert_eq!(&s[..5], b"test\n");
    assert!(s[5..].iter().all(|x| *x == 0));

    let mut a = t!(entries.next().await.unwrap());
    let mut s = Vec::new();
    assert_eq!(&*a.header().path_bytes(), b"sparse_end.txt");
    t!(a.read_to_end(&mut s).await);
    assert!(s[..s.len() - 9].iter().all(|x| *x == 0));
    assert_eq!(&s[s.len() - 9..], b"test_end\n");

    let mut a = t!(entries.next().await.unwrap());
    let mut s = Vec::new();
    assert_eq!(&*a.header().path_bytes(), b"sparse_ext.txt");
    assert!(a.effective_size() > t!(a.header().entry_size()));
    t!(a.read_to_end(&mut s).await);
    assert_eq!(a.effective_size(), s.len() as u64);
    assert!(s[..0x1000].iter().all(|x| *x == 0));
    assert_eq!(&s[0x1000..0x1000 + 5], b"text\n");
    assert!(s[0x1000 + 5..0x3000].iter().all(|x| *x == 0));
    assert_eq!(&s[0x3000..0x3000 + 5], b"text\n");
    assert!(s[0x3000 + 5..0x5000].iter().all(|x| *x == 0));
    assert_eq!(&s[0x5000..0x5000 + 5], b"text\n");
    assert!(s[0x5000 + 5..0x7000].iter().all(|x| *x == 0));
    assert_eq!(&s[0x7000..0x7000 + 5], b"text\n");
    assert!(s[0x7000 + 5..0x9000].iter().all(|x| *x == 0));
    assert_eq!(&s[0x9000..0x9000 + 5], b"text\n");
    assert!(s[0x9000 + 5..0xb000].iter().all(|x| *x == 0));
    assert_eq!(&s[0xb000..0xb000 + 5], b"text\n");

    let mut a = t!(entries.next().await.unwrap());
    let mut s = Vec::new();
    assert_eq!(&*a.header().path_bytes(), b"sparse.txt");
    t!(a.read_to_end(&mut s).await);
    assert!(s[..0x1000].iter().all(|x| *x == 0));
    assert_eq!(&s[0x1000..0x1000 + 6], b"hello\n");
    assert!(s[0x1000 + 6..0x2fa0].iter().all(|x| *x == 0));
    assert_eq!(&s[0x2fa0..0x2fa0 + 6], b"world\n");
    assert!(s[0x2fa0 + 6..0x4000].iter().all(|x| *x == 0));

    assert!(entries.next().await.is_none());
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn extract_sparse() {
    let rdr = tar!("sparse.tar");
    let ar = Archive::new(rdr);
    let td = t!(TempBuilder::new().prefix("async-tar").tempdir());
    t!(ar.unpack(td.path()).await);

    let mut s = Vec::new();
    t!(t!(File::open(td.path().join("sparse_begin.txt")).await)
        .read_to_end(&mut s)
        .await);
    assert_eq!(&s[..5], b"test\n");
    assert!(s[5..].iter().all(|x| *x == 0));

    s.clear();
    t!(t!(File::open(td.path().join("sparse_end.txt")).await)
        .read_to_end(&mut s)
        .await);
    assert!(s[..s.len() - 9].iter().all(|x| *x == 0));
    assert_eq!(&s[s.len() - 9..], b"test_end\n");

    s.clear();
    t!(t!(File::open(td.path().join("sparse_ext.txt")).await)
        .read_to_end(&mut s)
        .await);
    assert!(s[..0x1000].iter().all(|x| *x == 0));
    assert_eq!(&s[0x1000..0x1000 + 5], b"text\n");
    assert!(s[0x1000 + 5..0x3000].iter().all(|x| *x == 0));
    assert_eq!(&s[0x3000..0x3000 + 5], b"text\n");
    assert!(s[0x3000 + 5..0x5000].iter().all(|x| *x == 0));
    assert_eq!(&s[0x5000..0x5000 + 5], b"text\n");
    assert!(s[0x5000 + 5..0x7000].iter().all(|x| *x == 0));
    assert_eq!(&s[0x7000..0x7000 + 5], b"text\n");
    assert!(s[0x7000 + 5..0x9000].iter().all(|x| *x == 0));
    assert_eq!(&s[0x9000..0x9000 + 5], b"text\n");
    assert!(s[0x9000 + 5..0xb000].iter().all(|x| *x == 0));
    assert_eq!(&s[0xb000..0xb000 + 5], b"text\n");

    s.clear();
    t!(t!(File::open(td.path().join("sparse.txt")).await)
        .read_to_end(&mut s)
        .await);
    assert!(s[..0x1000].iter().all(|x| *x == 0));
    assert_eq!(&s[0x1000..0x1000 + 6], b"hello\n");
    assert!(s[0x1000 + 6..0x2fa0].iter().all(|x| *x == 0));
    assert_eq!(&s[0x2fa0..0x2fa0 + 6], b"world\n");
    assert!(s[0x2fa0 + 6..0x4000].iter().all(|x| *x == 0));
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn path_separators() {
    let mut ar = Builder::new(Vec::new());
    let td = t!(TempBuilder::new().prefix("async-tar").tempdir());

    let path = td.path().join("test");
    t!(create_file_with_contents(&path, b"test").await);

    let short_path: PathBuf = repeat_n("abcd", 2).collect();
    let long_path: PathBuf = repeat_n("abcd", 50).collect();

    // Make sure UStar headers normalize to Unix path separators
    let mut header = Header::new_ustar();

    t!(header.set_path(&short_path));
    assert_eq!(t!(header.path()), short_path);
    assert!(!header.path_bytes().contains(&b'\\'));

    t!(header.set_path(&long_path));
    assert_eq!(t!(header.path()), long_path);
    assert!(!header.path_bytes().contains(&b'\\'));

    // Make sure GNU headers normalize to Unix path separators,
    // including the `@LongLink` fallback used by `append_file`.
    t!(ar
        .append_file(&short_path, &mut t!(File::open(&path).await))
        .await);
    t!(ar
        .append_file(&long_path, &mut t!(File::open(&path).await))
        .await);

    let rd = t!(ar.into_inner().await);
    let ar = Archive::new(&rd[..]);
    let mut entries = t!(ar.entries());

    let entry = t!(entries.next().await.unwrap());
    assert_eq!(t!(entry.path()), short_path);
    assert!(!entry.path_bytes().contains(&b'\\'));

    let entry = t!(entries.next().await.unwrap());
    assert_eq!(t!(entry.path()), long_path);
    assert!(!entry.path_bytes().contains(&b'\\'));

    let entry = entries.next().await;
    assert!(entry.is_none());
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
#[cfg(unix)]
async fn append_path_symlink() {
    use std::{borrow::Cow, env, os::unix::fs::symlink};

    let mut ar = Builder::new(Vec::new());
    ar.follow_symlinks(false);
    let td = t!(TempBuilder::new().prefix("async-tar").tempdir());

    let long_linkname = "abcd".repeat(30);
    let long_pathname = "dcba".repeat(30);
    t!(env::set_current_dir(td.path()));
    // "short" path name / short link name
    t!(symlink("testdest", "test"));
    t!(ar.append_path("test").await);
    // short path name / long link name
    t!(symlink(&long_linkname, "test2"));
    t!(ar.append_path("test2").await);
    // long path name / long link name
    t!(symlink(&long_linkname, &long_pathname));
    t!(ar.append_path(&long_pathname).await);

    let rd = t!(ar.into_inner().await);
    let ar = Archive::new(&rd[..]);
    let mut entries = t!(ar.entries());

    let entry = t!(entries.next().await.unwrap());
    assert_eq!(t!(entry.path()), Path::new("test"));
    assert_eq!(
        t!(entry.link_name()),
        Some(Cow::from(Path::new("testdest")))
    );
    assert_eq!(t!(entry.header().size()), 0);

    let entry = t!(entries.next().await.unwrap());
    assert_eq!(t!(entry.path()), Path::new("test2"));
    assert_eq!(
        t!(entry.link_name()),
        Some(Cow::from(Path::new(&long_linkname)))
    );
    assert_eq!(t!(entry.header().size()), 0);

    let entry = t!(entries.next().await.unwrap());
    assert_eq!(t!(entry.path()), Path::new(&long_pathname));
    assert_eq!(
        t!(entry.link_name()),
        Some(Cow::from(Path::new(&long_linkname)))
    );
    assert_eq!(t!(entry.header().size()), 0);

    assert!(entries.next().await.is_none());
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn name_with_slash_doesnt_fool_long_link_and_bsd_compat() {
    let td = t!(TempBuilder::new().prefix("async-tar").tempdir());

    let mut ar = Builder::new(Vec::new());

    let mut h = Header::new_gnu();
    t!(h.set_path("././@LongLink"));
    h.set_size(4);
    h.set_entry_type(EntryType::new(b'L'));
    h.set_cksum();
    t!(ar.append(&h, "foo\0".as_bytes()).await);

    let mut header = Header::new_gnu();
    header.set_entry_type(EntryType::Regular);
    t!(header.set_path("testdir/"));
    header.set_size(0);
    header.set_cksum();
    t!(ar.append(&header, &mut io::empty()).await);

    // Extracting
    let rdr = t!(ar.into_inner().await);
    let ar = Archive::new(&rdr[..]);
    t!(ar.clone().unpack(td.path()).await);

    // Iterating
    let rdr = ar.into_inner().map_err(|_| ()).unwrap();
    let ar = Archive::new(rdr);
    assert!(t!(ar.entries()).all(|fr| fr.is_ok()).await);

    assert!(td.path().join("foo").is_file());
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn insert_local_file_different_name() {
    for i in 0..100 {
        println!("----- {i} ---");
        let mut ar = Builder::new(Vec::new());
        let td = t!(TempBuilder::new().prefix("async-tar").tempdir());
        let path = td.path().join("directory");
        t!(fs::create_dir(&path).await);
        ar.append_path_with_name(&path, "archive/dir")
            .await
            .unwrap();
        let path = td.path().join("file");
        t!(create_file_with_contents(&path, b"test").await);
        ar.append_path_with_name(&path, "archive/dir/f")
            .await
            .unwrap();

        let rd = t!(ar.into_inner().await);
        let ar = Archive::new(&rd[..]);
        let mut entries = t!(ar.entries());
        let entry = t!(entries.next().await.unwrap());
        assert_eq!(t!(entry.path()), Path::new("archive/dir"));
        let entry = t!(entries.next().await.unwrap());
        assert_eq!(t!(entry.path()), Path::new("archive/dir/f"));
        let entry = entries.next().await;
        assert!(entry.is_none());
    }
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
#[cfg(unix)]
async fn tar_directory_containing_symlink_to_directory() {
    use std::os::unix::fs::symlink;

    let td = t!(TempBuilder::new().prefix("async-tar").tempdir());
    let dummy_src = t!(TempBuilder::new().prefix("dummy_src").tempdir());
    let dummy_dst = td.path().join("dummy_dst");
    let mut ar = Builder::new(Vec::new());
    t!(symlink(dummy_src.path().display().to_string(), &dummy_dst));

    assert!(dummy_dst.read_link().is_ok());
    assert!(dummy_dst.read_link().unwrap().is_dir());
    ar.append_dir_all("symlinks", td.path()).await.unwrap();
    ar.finish().await.unwrap();
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn long_path() {
    let td = t!(TempBuilder::new().prefix("tar-rs").tempdir());
    let rdr = tar!("7z_long_path.tar");
    let ar = Archive::new(rdr);
    ar.unpack(td.path()).await.unwrap();
}

const BLOCK: usize = 512;

/// Append `data` as 512-byte tar blocks, zero-padding the last one.
fn push_block(out: &mut Vec<u8>, data: &[u8]) {
    out.extend_from_slice(data);
    let rem = data.len() % BLOCK;
    if rem != 0 {
        out.extend(repeat_n(0u8, BLOCK - rem));
    }
}

/// Encode a pax record `"<len> key=value\n"`, where `<len>` includes itself.
fn pax_record(key: &str, value: &str) -> Vec<u8> {
    let mut len = key.len() + value.len() + 3; // one ' ', one '=', one '\n'
    loop {
        let candidate = format!("{len} {key}={value}\n");
        if candidate.len() == len {
            return candidate.into_bytes();
        }
        len = candidate.len();
    }
}

/// Regression test for GHSA-35rm-7j9c-2f7m (PAX extension-header desync).
///
/// An `x -> L -> file` stream is rejected, so its smuggled member never surfaces
/// in the stream or on disk.
#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn pax_size_not_applied_to_intermediary_longname() {
    // B0: PAX local-extension header whose records declare size = 2 blocks.
    let recs = pax_record("size", &(BLOCK * 2).to_string());
    let mut x = Header::new_ustar();
    t!(x.set_path("PaxHeaders/0"));
    x.set_entry_type(EntryType::new(b'x'));
    x.set_size(recs.len() as u64);
    x.set_cksum();

    // B3: longname for the next file; the GNU body is exactly `name + NUL`.
    let longname = b"GNU_SEES_THIS.txt\0";
    // B2: longname header, sized to its own body (one block on the wire).
    let mut long = Header::new_gnu();
    t!(long.set_path("././@LongLink"));
    long.set_entry_type(EntryType::new(b'L'));
    long.set_size(longname.len() as u64);
    long.set_cksum();

    // B4: the file the PAX `size` legitimately describes (own size 1 block).
    let mut placeholder = Header::new_ustar();
    t!(placeholder.set_path("placeholder_A"));
    placeholder.set_entry_type(EntryType::Regular);
    placeholder.set_size(BLOCK as u64);
    placeholder.set_cksum();

    // B5: a second file header, the smuggled payload. To a correct parser this
    // is opaque data inside `placeholder_A`; a desynced parser parses it.
    let smuggled_body = b"#!/bin/sh\n# SMUGGLED ENTRY: invisible to a GNU-tar-based scanner\n";
    let mut smuggled = Header::new_ustar();
    t!(smuggled.set_path("hidden_payload.sh"));
    smuggled.set_entry_type(EntryType::Regular);
    smuggled.set_size(smuggled_body.len() as u64);
    smuggled.set_cksum();

    let mut tar = Vec::new();
    push_block(&mut tar, x.as_bytes()); // B0
    push_block(&mut tar, &recs); // B1
    push_block(&mut tar, long.as_bytes()); // B2
    push_block(&mut tar, longname); // B3
    push_block(&mut tar, placeholder.as_bytes()); // B4
    push_block(&mut tar, smuggled.as_bytes()); // B5
    push_block(&mut tar, smuggled_body); // B6
    tar.extend(repeat_n(0u8, BLOCK * 2)); // EOF

    let mut entries = t!(Archive::new(&tar[..]).entries());
    while let Some(Ok(entry)) = entries.next().await {
        assert_ne!(&*entry.path_bytes(), b"hidden_payload.sh");
    }
    assert!(is_rejected(&tar).await);

    let td = t!(TempBuilder::new().prefix("async-tar").tempdir());
    assert!(Archive::new(&tar[..]).unpack(td.path()).await.is_err());
    assert!(!td.path().join("hidden_payload.sh").exists());
}

/// Regression test for the buffered-PAX state leak, adjacent to
/// GHSA-35rm-7j9c-2f7m and not covered by the extension-header guard.
///
/// The records buffered for an `x` header are cleared from one copy but not the
/// copy used for `size`/`uid`/`gid`, so the size bleeds onto the next entry. A
/// `size` for one file followed by an unrelated file must not truncate the
/// second file.
#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn pax_size_does_not_leak_to_subsequent_entry() {
    let first_body = b"first-file-7"; // 12 bytes
    let second_body = b"second-file-should-be-read-in-full-42-bytes"; // 43 bytes

    // B0: PAX local-extension header carrying `size` for the FIRST file only.
    let recs = pax_record("size", &first_body.len().to_string());
    let mut x = Header::new_ustar();
    t!(x.set_path("PaxHeaders/0"));
    x.set_entry_type(EntryType::new(b'x'));
    x.set_size(recs.len() as u64);
    x.set_cksum();

    // B2/B3: first file. Header size 0, so its length comes only from the pax
    // `size` record (proving the override is live).
    let mut first = Header::new_ustar();
    t!(first.set_path("first.txt"));
    first.set_entry_type(EntryType::Regular);
    first.set_size(0);
    first.set_cksum();

    // B4/B5: second file, with its own size and no pax header.
    let mut second = Header::new_ustar();
    t!(second.set_path("second.txt"));
    second.set_entry_type(EntryType::Regular);
    second.set_size(second_body.len() as u64);
    second.set_cksum();

    let mut tar = Vec::new();
    push_block(&mut tar, x.as_bytes()); // B0
    push_block(&mut tar, &recs); // B1
    push_block(&mut tar, first.as_bytes()); // B2
    push_block(&mut tar, first_body); // B3
    push_block(&mut tar, second.as_bytes()); // B4
    push_block(&mut tar, second_body); // B5
    tar.extend(repeat_n(0u8, BLOCK * 2)); // EOF

    let ar = Archive::new(&tar[..]);
    let mut entries = t!(ar.entries());

    let mut e1 = t!(entries.next().await.unwrap());
    assert_eq!(&*e1.path_bytes(), b"first.txt");
    assert_eq!(t!(e1.header().size()), 0);
    assert_eq!(e1.effective_size(), first_body.len() as u64);
    let mut b1 = Vec::new();
    t!(e1.read_to_end(&mut b1).await);
    assert_eq!(e1.effective_size(), first_body.len() as u64);
    assert_eq!(b1, first_body, "first file read incorrectly");

    let mut e2 = t!(entries.next().await.unwrap());
    assert_eq!(&*e2.path_bytes(), b"second.txt");
    assert_eq!(e2.effective_size(), second_body.len() as u64);
    let mut b2 = Vec::new();
    t!(e2.read_to_end(&mut b2).await);
    // If the buffered PAX size leaked, this is truncated to first_body.len().
    assert_eq!(
        b2,
        second_body,
        "PAX `size` from the first entry leaked onto the second entry: \
         second file read as {} bytes instead of {}",
        b2.len(),
        second_body.len(),
    );
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn pax_last_path_wins() {
    let mut recs = pax_record("path", "first.txt");
    recs.extend(pax_record("path", "second.txt"));
    let mut x = Header::new_ustar();
    t!(x.set_path("PaxHeaders/0"));
    x.set_entry_type(EntryType::new(b'x'));
    x.set_size(recs.len() as u64);
    x.set_cksum();

    let body = b"hello\n";
    let mut file = Header::new_ustar();
    t!(file.set_path("header.txt"));
    file.set_entry_type(EntryType::Regular);
    file.set_size(body.len() as u64);
    file.set_cksum();

    let mut tar = Vec::new();
    push_block(&mut tar, x.as_bytes());
    push_block(&mut tar, &recs);
    push_block(&mut tar, file.as_bytes());
    push_block(&mut tar, body);
    tar.extend(repeat_n(0u8, BLOCK * 2));

    let mut entries = t!(Archive::new(&tar[..]).entries());
    let entry = t!(entries.next().await.unwrap());
    assert_eq!(&*entry.path_bytes(), b"second.txt");

    let td = t!(TempBuilder::new().prefix("async-tar").tempdir());
    t!(Archive::new(&tar[..]).unpack(td.path()).await);
    assert!(td.path().join("second.txt").exists());
    assert!(!td.path().join("first.txt").exists());
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn pax_last_linkpath_wins() {
    let mut recs = pax_record("linkpath", "first-target.txt");
    recs.extend(pax_record("linkpath", "pax-target.txt"));
    let mut x = Header::new_ustar();
    t!(x.set_path("PaxHeaders/0"));
    x.set_entry_type(EntryType::new(b'x'));
    x.set_size(recs.len() as u64);
    x.set_cksum();

    let mut link = Header::new_ustar();
    t!(link.set_path("link"));
    link.set_entry_type(EntryType::Symlink);
    t!(link.set_link_name("ustar-target.txt"));
    link.set_size(0);
    link.set_cksum();

    let mut tar = Vec::new();
    push_block(&mut tar, x.as_bytes());
    push_block(&mut tar, &recs);
    push_block(&mut tar, link.as_bytes());
    tar.extend(repeat_n(0u8, BLOCK * 2));

    let mut entries = t!(Archive::new(&tar[..]).entries());
    let entry = t!(entries.next().await.unwrap());
    assert_eq!(&*entry.link_name_bytes().unwrap(), b"pax-target.txt");
}

async fn read_entries<R: Read + Unpin>(reader: R) -> Vec<(Vec<u8>, Vec<u8>)> {
    let mut entries = t!(Archive::new(reader).entries());
    let mut out = Vec::new();
    while let Some(entry) = entries.next().await {
        let mut entry = t!(entry);
        let mut data = Vec::new();
        t!(entry.read_to_end(&mut data).await);
        out.push((entry.path_bytes().into_owned(), data));
    }
    out
}

fn sparse_octal(n: u64) -> [u8; 12] {
    let mut field = [0; 12];
    field[..11].copy_from_slice(format!("{n:011o}").as_bytes());
    field
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn two_extended_sparse_entries() {
    let mut tar = tar!("sparse.tar")[2048..6144].repeat(2);
    tar.extend(repeat_n(0u8, BLOCK * 2));

    let entries = read_entries(&tar[..]).await;
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0], entries[1]);
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn sparse_extension_does_not_carry_to_next_entry() {
    let mut carrier = Header::new_gnu();
    t!(carrier.set_path("carrier"));
    carrier.set_entry_type(EntryType::new(b'S'));
    carrier.set_size(1024);
    {
        let gnu = carrier.as_gnu_mut().unwrap();
        gnu.sparse = array::from_fn(|_| sparse_slot(1024, 0));
        gnu.sparse[0] = sparse_slot(0, 1024);
        gnu.isextended = [1];
        gnu.realsize = sparse_octal(1024);
    }
    carrier.set_cksum();

    let mut smuggled = Header::new_ustar();
    t!(smuggled.set_path("smuggled.txt"));
    smuggled.set_size(0);
    smuggled.set_cksum();

    let mut tar = tar!("sparse.tar")[2048..6144].to_vec();
    push_block(&mut tar, carrier.as_bytes());
    push_block(&mut tar, &[0; BLOCK]);
    push_block(&mut tar, &[b'A'; BLOCK]);
    push_block(&mut tar, smuggled.as_bytes());
    tar.extend(repeat_n(0u8, BLOCK * 2));

    let entries = read_entries(&tar[..]).await;
    let names: Vec<_> = entries.iter().map(|(path, _)| &path[..]).collect();
    assert_eq!(names, [&b"sparse_ext.txt"[..], b"carrier"]);
    assert_eq!(&entries[1].1[..BLOCK], &[b'A'; BLOCK][..]);
    assert_eq!(&entries[1].1[BLOCK..], smuggled.as_bytes());
}

fn sparse_slot(offset: u64, len: u64) -> GnuSparseHeader {
    GnuSparseHeader {
        offset: sparse_octal(offset),
        numbytes: sparse_octal(len),
    }
}

fn empty_slot() -> GnuSparseHeader {
    GnuSparseHeader {
        offset: [0; 12],
        numbytes: [0; 12],
    }
}

fn sparse_member(slots: [GnuSparseHeader; 4], ext_headers: usize) -> Vec<u8> {
    let mut member = Header::new_gnu();
    t!(member.set_path("sparse"));
    member.set_entry_type(EntryType::new(b'S'));
    member.set_size(BLOCK as u64);
    {
        let gnu = member.as_gnu_mut().unwrap();
        gnu.sparse = slots;
        gnu.isextended = [u8::from(ext_headers > 0)];
        gnu.realsize = sparse_octal(BLOCK as u64);
    }
    member.set_cksum();

    let mut tar = Vec::new();
    push_block(&mut tar, member.as_bytes());
    for i in 0..ext_headers {
        let mut ext = GnuExtSparseHeader::new();
        ext.sparse = array::from_fn(|_| sparse_slot(BLOCK as u64, 0));
        ext.isextended = [u8::from(i + 1 < ext_headers)];
        push_block(&mut tar, ext.as_bytes());
    }
    push_block(&mut tar, &[b'A'; BLOCK]);
    tar.extend(repeat_n(0u8, BLOCK * 2));
    tar
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn sparse_maps_over_their_limit_are_rejected() {
    let slots = || {
        array::from_fn(|i| match i {
            0 => sparse_slot(0, BLOCK as u64),
            _ => sparse_slot(BLOCK as u64, 0),
        })
    };

    let entries = read_entries(&sparse_member(slots(), 2048)[..]).await;
    assert_eq!(entries, [(b"sparse".to_vec(), vec![b'A'; BLOCK])]);

    assert!(is_rejected(&sparse_member(slots(), 2049)).await);

    let small = sparse_member(slots(), 2);
    let limited = ArchiveBuilder::new(&small[..]).set_max_gnu_sparse_map_size(BLOCK as u64);
    assert!(read_with(limited).await.is_err());

    // Four slots in the header and 21 in each extension, including zero-length runs.
    let limited = |entries, blocks| {
        ArchiveBuilder::new(&small[..])
            .set_max_sparse_entries(entries)
            .set_max_sparse_continuation_blocks(blocks)
    };
    assert_eq!(t!(read_with(limited(46, 2)).await), 1);
    assert!(read_with(limited(45, 2)).await.is_err());
    assert!(read_with(limited(46, 1)).await.is_err());
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn sparse_maps_with_an_entry_after_an_empty_slot_are_rejected() {
    let data = || sparse_slot(0, BLOCK as u64);

    let slot_after_empty = [empty_slot(), data(), empty_slot(), empty_slot()];
    assert!(is_rejected(&sparse_member(slot_after_empty, 0)).await);

    let extended_after_empty = [data(), empty_slot(), empty_slot(), empty_slot()];
    assert!(is_rejected(&sparse_member(extended_after_empty, 1)).await);
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn sparse_limits_apply_per_member_across_pending_reads() {
    // Four map entries in the main header and two in the continuation.
    let mut tar = tar!("sparse.tar")[2048..6144].repeat(2);
    tar.extend(repeat_n(0, BLOCK * 2));
    let reader = PendingReader {
        data: &tar,
        is_pending: false,
    };
    let archive = ArchiveBuilder::new(reader)
        .set_max_physical_entries(2)
        .set_max_sparse_entries(6)
        .set_max_sparse_continuation_blocks(1)
        .build();
    let mut entries = t!(archive.entries());
    for _ in 0..2 {
        // Drop the next future on every Pending, including mid-continuation.
        let entry = poll_fn(|cx| pin!(entries.next()).poll(cx)).await;
        assert_eq!(t!(entry.unwrap()).path_bytes().as_ref(), b"sparse_ext.txt");
    }
    assert!(entries.next().await.is_none());

    for limit in [0, 3, 5] {
        let archive = ArchiveBuilder::new(&tar[..])
            .set_max_sparse_entries(limit)
            .build();
        let mut entries = t!(archive.entries());
        assert!(entries.next().await.unwrap().is_err());
        assert!(entries.next().await.is_none());
    }
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn sparse_limits_stop_before_the_next_block() {
    let tar = &tar!("sparse.tar")[2048..6144];
    for archive in [
        ArchiveBuilder::new(tar).set_max_sparse_entries(3),
        ArchiveBuilder::new(tar).set_max_sparse_continuation_blocks(0),
        ArchiveBuilder::new(tar)
            .set_max_gnu_sparse_map_size(511)
            .set_max_sparse_continuation_blocks(1),
    ] {
        let archive = archive.build();
        let mut entries = t!(archive.clone().entries());
        assert!(entries.next().await.unwrap().is_err());
        drop(entries);
        assert_eq!(archive.into_inner().unwrap().len(), tar.len() - BLOCK);
    }
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn sparse_maps_extend_on_any_nonzero_flag() {
    let slots = array::from_fn(|i| match i {
        0 => sparse_slot(0, BLOCK as u64),
        _ => sparse_slot(BLOCK as u64, 0),
    });
    let mut tar = sparse_member(slots, 2);
    let mut header = Header::new_gnu();
    header.as_mut_bytes().copy_from_slice(&tar[..BLOCK]);
    header.as_gnu_mut().unwrap().isextended = [2];
    header.set_cksum();
    tar[..BLOCK].copy_from_slice(header.as_bytes());
    tar[2 * BLOCK - 8] = 2;

    let entries = read_entries(&tar[..]).await;
    assert_eq!(entries, [(b"sparse".to_vec(), vec![b'A'; BLOCK])]);
}

struct PendingReader<'a> {
    data: &'a [u8],
    is_pending: bool,
}

impl PendingReader<'_> {
    fn toggle_pending(&mut self, cx: &mut Context<'_>) -> bool {
        self.is_pending = !self.is_pending;
        if self.is_pending {
            cx.waker().wake_by_ref();
        }
        self.is_pending
    }
}

#[cfg(feature = "runtime-smol")]
impl Read for PendingReader<'_> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut [u8],
    ) -> Poll<io::Result<usize>> {
        if self.toggle_pending(cx) {
            return Poll::Pending;
        }
        let n = buf.len().min(self.data.len()).min(7);
        buf[..n].copy_from_slice(&self.data[..n]);
        self.data = &self.data[n..];
        Poll::Ready(Ok(n))
    }
}

#[cfg(feature = "runtime-tokio")]
impl Read for PendingReader<'_> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.toggle_pending(cx) {
            return Poll::Pending;
        }
        let n = buf.remaining().min(self.data.len()).min(7);
        buf.put_slice(&self.data[..n]);
        self.data = &self.data[n..];
        Poll::Ready(Ok(()))
    }
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn pending_reads_do_not_change_entries() {
    let name = format!("long/{}/sparse_ext.txt", "n".repeat(120));
    let mut long = Header::new_gnu();
    t!(long.set_path("././@LongLink"));
    long.set_entry_type(EntryType::new(b'L'));
    long.set_size(name.len() as u64 + 1);
    long.set_cksum();
    let mut long_sparse = Vec::new();
    push_block(&mut long_sparse, long.as_bytes());
    push_block(&mut long_sparse, format!("{name}\0").as_bytes());
    long_sparse.extend_from_slice(&tar!("sparse.tar")[2048..6144]);
    long_sparse.extend(repeat_n(0u8, BLOCK * 2));

    let archives = [
        tar!("7z_long_path.tar"),
        tar!("pax.tar"),
        tar!("pax2.tar"),
        &long_sparse[..],
    ];
    for archive in archives {
        let expected = read_entries(archive).await;
        let reader = PendingReader {
            data: archive,
            is_pending: false,
        };
        assert_eq!(read_entries(reader).await, expected);
    }
    assert_eq!(read_entries(&long_sparse[..]).await[0].0, name.as_bytes());
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn entries_end_after_an_error() {
    let tar = &tar!("reading_files.tar")[..600];

    let mut entries = t!(Archive::new(tar).entries());
    assert!(entries.next().await.unwrap().is_ok());
    assert!(entries.next().await.unwrap().is_err());
    assert!(entries.next().await.is_none());

    let mut raw = t!(Archive::new(tar).entries_raw());
    assert!(raw.next().await.unwrap().is_ok());
    assert!(raw.next().await.unwrap().is_err());
    assert!(raw.next().await.is_none());
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn ustar_with_nul_version_reads_prefix() {
    let path = format!("{}/{}", "p".repeat(60), "n".repeat(60));
    let mut header = Header::new_ustar();
    t!(header.set_path(&path));
    header.set_size(0);
    header.as_mut_bytes()[263..265].copy_from_slice(b"\0\0");
    header.set_cksum();

    let mut tar = Vec::new();
    push_block(&mut tar, header.as_bytes());
    tar.extend(repeat_n(0u8, BLOCK * 2));

    let entries = read_entries(&tar[..]).await;
    assert_eq!(entries[0].0, path.as_bytes());
}

fn dataless_member(typeflag: u8, size: u64, pax_size: Option<u64>) -> Vec<u8> {
    let mut tar = Vec::new();
    if let Some(pax_size) = pax_size {
        let recs = pax_record("size", &pax_size.to_string());
        let mut x = Header::new_ustar();
        t!(x.set_path("PaxHeaders/0"));
        x.set_entry_type(EntryType::new(b'x'));
        x.set_size(recs.len() as u64);
        x.set_cksum();
        push_block(&mut tar, x.as_bytes());
        push_block(&mut tar, &recs);
    }

    let mut member = Header::new_ustar();
    t!(member.set_path("member"));
    member.set_entry_type(EntryType::new(typeflag));
    if typeflag == b'1' || typeflag == b'2' {
        t!(member.set_link_name("target"));
    }
    member.set_size(size);
    member.set_cksum();
    push_block(&mut tar, member.as_bytes());

    let mut next = Header::new_ustar();
    t!(next.set_path("next"));
    next.set_size(0);
    next.set_cksum();
    push_block(&mut tar, next.as_bytes());
    tar.extend(repeat_n(0u8, BLOCK * 2));
    tar
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn size_on_entry_without_data_is_rejected() {
    let cases = [
        (b'5', 512, None),
        (b'1', 512, None),
        (b'5', 0, Some(512)),
        (b'1', 0, Some(512)),
        (b'2', 0, Some(512)),
    ];
    for (typeflag, size, pax_size) in cases {
        let tar = dataless_member(typeflag, size, pax_size);
        let mut entries = t!(Archive::new(&tar[..]).entries());
        let first = entries.next().await.unwrap();
        assert!(first.is_err(), "typeflag {}", typeflag as char);
    }

    let tar = dataless_member(b'5', 0, Some(0));
    assert_eq!(read_entries(&tar[..]).await.len(), 2);
}

fn push_pax(tar: &mut Vec<u8>, records: &[u8]) {
    let mut x = Header::new_ustar();
    t!(x.set_path("PaxHeaders/0"));
    x.set_entry_type(EntryType::new(b'x'));
    x.set_size(records.len() as u64);
    x.set_cksum();
    push_block(tar, x.as_bytes());
    push_block(tar, records);
}

fn push_gnu_long(tar: &mut Vec<u8>, typeflag: u8, name: &str) {
    let mut long = Header::new_gnu();
    t!(long.set_path("././@LongLink"));
    long.set_entry_type(EntryType::new(typeflag));
    long.set_size(name.len() as u64 + 1);
    long.set_cksum();
    push_block(tar, long.as_bytes());
    push_block(tar, format!("{name}\0").as_bytes());
}

fn push_member(tar: &mut Vec<u8>, entry_type: EntryType) {
    let mut member = Header::new_gnu();
    t!(member.set_path("from-header"));
    member.set_entry_type(entry_type);
    if entry_type == EntryType::Symlink {
        t!(member.set_link_name("from-header"));
    }
    member.set_size(0);
    member.set_cksum();
    push_block(tar, member.as_bytes());
    tar.extend(repeat_n(0u8, BLOCK * 2));
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn gnu_and_pax_extensions_on_one_member_are_rejected() {
    let mut pax_then_gnu = Vec::new();
    push_pax(&mut pax_then_gnu, &pax_record("path", "from-pax"));
    push_gnu_long(&mut pax_then_gnu, b'L', "from-gnu");
    push_member(&mut pax_then_gnu, EntryType::Regular);

    let mut gnu_then_pax = Vec::new();
    push_gnu_long(&mut gnu_then_pax, b'L', "from-gnu");
    push_pax(&mut gnu_then_pax, &pax_record("path", "from-pax"));
    push_member(&mut gnu_then_pax, EntryType::Regular);

    let mut links = Vec::new();
    push_pax(&mut links, &pax_record("linkpath", "from-pax"));
    push_gnu_long(&mut links, b'K', "from-gnu");
    push_member(&mut links, EntryType::Symlink);

    let mut gnu_and_mtime = Vec::new();
    push_gnu_long(&mut gnu_and_mtime, b'L', "from-gnu");
    push_pax(&mut gnu_and_mtime, &pax_record("mtime", "1"));
    push_member(&mut gnu_and_mtime, EntryType::Regular);

    let mut size_then_gnu = Vec::new();
    push_pax(&mut size_then_gnu, &pax_record("size", "512"));
    push_gnu_long(&mut size_then_gnu, b'L', "from-gnu");
    push_member(&mut size_then_gnu, EntryType::Regular);

    for tar in [
        pax_then_gnu,
        gnu_then_pax,
        links,
        gnu_and_mtime,
        size_then_gnu,
    ] {
        assert!(is_rejected(&tar).await);
    }
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn pax_global_header_before_member_is_rejected() {
    let comment = pax_record("comment", "global");
    let mut global = Header::new_ustar();
    t!(global.set_path("GlobalHead"));
    global.set_entry_type(EntryType::new(b'g'));
    global.set_size(comment.len() as u64);
    global.set_cksum();

    let mut tar = Vec::new();
    push_pax(&mut tar, &pax_record("path", "from-pax"));
    push_block(&mut tar, global.as_bytes());
    push_block(&mut tar, &comment);
    push_member(&mut tar, EntryType::Regular);

    let mut entries = t!(Archive::new(&tar[..]).entries());
    assert!(entries.next().await.unwrap().is_err());

    let mut tar = Vec::new();
    push_block(&mut tar, global.as_bytes());
    push_block(&mut tar, &comment);
    push_pax(&mut tar, &pax_record("path", "from-pax"));
    push_member(&mut tar, EntryType::Regular);
    let names: Vec<_> = read_entries(&tar[..])
        .await
        .into_iter()
        .map(|(path, _)| path)
        .collect();
    assert_eq!(names, [&b"GlobalHead"[..], b"from-pax"]);
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn unread_extension_headers_are_rejected() {
    let records = pax_record("path", "renamed");
    let mut without_magic = Header::new_old();
    t!(without_magic.set_path("PaxHeader"));
    without_magic.set_entry_type(EntryType::new(b'x'));
    without_magic.set_size(records.len() as u64);
    without_magic.set_cksum();

    let mut solaris = Header::new_ustar();
    t!(solaris.set_path("PaxHeader"));
    solaris.set_entry_type(EntryType::new(b'X'));
    solaris.set_size(records.len() as u64);
    solaris.set_cksum();

    for header in [without_magic, solaris] {
        let mut tar = Vec::new();
        push_block(&mut tar, header.as_bytes());
        push_block(&mut tar, &records);
        push_member(&mut tar, EntryType::Regular);

        let mut entries = t!(Archive::new(&tar[..]).entries());
        assert!(entries.next().await.unwrap().is_err());
    }
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn gnu_sparse_pax_records_are_rejected() {
    let mut name_only = pax_record("path", "path-name");
    name_only.extend(pax_record("GNU.sparse.name", "sparse-name"));
    let mut sparse_1_0 = pax_record("GNU.sparse.major", "1");
    sparse_1_0.extend(pax_record("GNU.sparse.minor", "0"));

    for records in [name_only, sparse_1_0] {
        let mut tar = Vec::new();
        push_pax(&mut tar, &records);
        push_member(&mut tar, EntryType::Regular);

        let mut entries = t!(Archive::new(&tar[..]).entries());
        assert!(entries.next().await.unwrap().is_err());
    }
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn empty_pax_path_is_rejected() {
    for (key, entry_type) in [
        ("path", EntryType::Regular),
        ("linkpath", EntryType::Symlink),
    ] {
        let mut tar = Vec::new();
        push_pax(&mut tar, &pax_record(key, ""));
        push_member(&mut tar, entry_type);

        let mut entries = t!(Archive::new(&tar[..]).entries());
        assert!(entries.next().await.unwrap().is_err(), "{key}");
    }

    let mut records = pax_record("path", "");
    records.extend(pax_record("path", "from-pax"));
    let mut tar = Vec::new();
    push_pax(&mut tar, &records);
    push_member(&mut tar, EntryType::Regular);
    assert_eq!(read_entries(&tar[..]).await[0].0, b"from-pax");
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn gnu_volume_label_is_not_unpacked() {
    let mut label = Header::new_gnu();
    t!(label.set_path("label"));
    label.set_entry_type(EntryType::new(b'V'));
    label.set_size(0);
    label.set_cksum();

    let mut tar = Vec::new();
    push_block(&mut tar, label.as_bytes());
    push_member(&mut tar, EntryType::Regular);

    let td = t!(TempBuilder::new().prefix("async-tar").tempdir());
    t!(Archive::new(&tar[..]).unpack(td.path()).await);
    assert!(td.path().join("from-header").exists());
    assert!(!td.path().join("label").exists());
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn malformed_pax_records_are_rejected() {
    let mut blank_line = pax_record("comment", "x");
    blank_line.push(b'\n');
    blank_line.extend(pax_record("path", "renamed"));
    let cases = [
        b"15 path=renamed\n".to_vec(),
        b"+16 path=renamed\n".to_vec(),
        blank_line,
    ];
    for records in cases {
        let mut tar = Vec::new();
        push_pax(&mut tar, &records);
        push_member(&mut tar, EntryType::Regular);

        let mut entries = t!(Archive::new(&tar[..]).entries());
        assert!(entries.next().await.unwrap().is_err());
    }
}

fn push_file(tar: &mut Vec<u8>, path: &str, data: &[u8]) {
    let mut header = Header::new_ustar();
    t!(header.set_path(path));
    header.set_size(data.len() as u64);
    header.set_cksum();
    push_block(tar, header.as_bytes());
    push_block(tar, data);
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn pax_records_after_nul_padding_are_rejected() {
    let mut smuggled = Vec::new();
    push_file(&mut smuggled, "smuggled.txt", b"pwned\n");
    let mut records = vec![0];
    records.extend(pax_record("size", &smuggled.len().to_string()));
    let mut tar = Vec::new();
    push_pax(&mut tar, &records);
    push_file(&mut tar, "carrier.txt", b"");
    tar.extend(&smuggled);
    tar.extend(repeat_n(0u8, BLOCK * 2));

    let mut entries = t!(Archive::new(&tar[..]).entries());
    let first = entries.next().await.unwrap();
    assert!(first.is_err());
    assert!(entries.next().await.is_none());
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn pax_records_with_nul_padding_read() {
    let mut records = pax_record("path", "padded.txt");
    records.extend([0; 3]);
    let mut tar = Vec::new();
    push_pax(&mut tar, &records);
    push_file(&mut tar, "from-header", b"data");
    tar.extend(repeat_n(0u8, BLOCK * 2));

    let entries = read_entries(&tar[..]).await;
    assert_eq!(entries, [(b"padded.txt".to_vec(), b"data".to_vec())]);
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn sizes_beyond_i64_max_are_rejected() {
    for size in [u64::MAX - 510, 1 << 63] {
        let mut smuggled = Vec::new();
        push_file(&mut smuggled, "smuggled.txt", b"pwned\n");

        let mut from_pax = Vec::new();
        push_pax(&mut from_pax, &pax_record("size", &size.to_string()));
        push_file(&mut from_pax, "carrier.txt", b"");

        let mut from_header = Vec::new();
        let mut header = Header::new_gnu();
        t!(header.set_path("carrier.txt"));
        header.set_size(size);
        header.set_cksum();
        push_block(&mut from_header, header.as_bytes());

        for mut tar in [from_pax, from_header] {
            tar.extend(&smuggled);
            tar.extend(repeat_n(0u8, BLOCK * 2));
            let mut entries = t!(Archive::new(&tar[..]).entries());
            assert!(entries.next().await.unwrap().is_err());
            assert!(entries.next().await.is_none());
        }
    }
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn names_ending_in_a_slash_with_data_are_rejected() {
    let mut smuggled = Vec::new();
    push_file(&mut smuggled, "smuggled.txt", b"");
    for header in [Header::new_old(), Header::new_gnu(), Header::new_ustar()] {
        for typeflag in [b'0', 0, b'7'] {
            let mut slash = header.clone();
            t!(slash.set_path("a/"));
            slash.as_old_mut().linkflag = [typeflag];
            slash.set_size(smuggled.len() as u64);
            slash.set_cksum();
            let mut tar = Vec::new();
            push_block(&mut tar, slash.as_bytes());
            tar.extend(&smuggled);
            tar.extend(repeat_n(0u8, BLOCK * 2));

            let mut entries = t!(Archive::new(&tar[..]).entries());
            assert!(entries.next().await.unwrap().is_err());
            assert!(entries.next().await.is_none());

            slash.set_size(0);
            slash.set_cksum();
            let mut tar = Vec::new();
            push_block(&mut tar, slash.as_bytes());
            tar.extend(repeat_n(0u8, BLOCK * 2));
            assert_eq!(read_entries(&tar[..]).await.len(), 1);
        }
    }
}

fn pax_comment(len: usize) -> Vec<u8> {
    let record = pax_record("comment", &"x".repeat(len));
    pax_record("comment", &"x".repeat(2 * len - record.len()))
}

async fn read_with(builder: ArchiveBuilder<&[u8]>) -> Result<usize, io::Error> {
    let mut entries = builder.build().entries()?;
    let mut count = 0;
    while let Some(entry) = entries.next().await {
        entry?;
        count += 1;
    }
    Ok(count)
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn extension_headers_over_their_limit_are_rejected() {
    let kib = 1024;
    let with_pax = |len| {
        let mut tar = Vec::new();
        push_pax(&mut tar, &pax_comment(len));
        push_file(&mut tar, "a", b"");
        tar.extend(repeat_n(0u8, BLOCK * 2));
        tar
    };
    let with_gnu = |len: usize| {
        let mut tar = Vec::new();
        push_gnu_long(&mut tar, b'L', &"a".repeat(len - 1));
        push_file(&mut tar, "a", b"");
        tar.extend(repeat_n(0u8, BLOCK * 2));
        tar
    };
    assert_eq!(pax_comment(256 * kib).len(), 256 * kib);

    let pax_at_limit = with_pax(256 * kib);
    let pax_over = with_pax(256 * kib + 1);
    let gnu_at_limit = with_gnu(128 * kib);
    let gnu_over = with_gnu(128 * kib + 1);
    assert_eq!(
        t!(read_with(ArchiveBuilder::new(&pax_at_limit[..])).await),
        1
    );
    assert_eq!(
        t!(read_with(ArchiveBuilder::new(&gnu_at_limit[..])).await),
        1
    );
    assert!(read_with(ArchiveBuilder::new(&pax_over[..])).await.is_err());
    assert!(read_with(ArchiveBuilder::new(&gnu_over[..])).await.is_err());

    let raised = |tar| {
        ArchiveBuilder::new(tar)
            .set_max_pax_extension_size(257 * kib as u64)
            .set_max_gnu_extension_size(129 * kib as u64)
    };
    assert_eq!(t!(read_with(raised(&pax_over[..])).await), 1);
    assert_eq!(t!(read_with(raised(&gnu_over[..])).await), 1);
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn pax_global_headers_over_their_total_limit_are_rejected() {
    let globals = |count| {
        let mut tar = Vec::new();
        for _ in 0..count {
            push_pax_global(&mut tar, &pax_comment(256 * 1024));
        }
        push_file(&mut tar, "a", b"");
        tar.extend(repeat_n(0u8, BLOCK * 2));
        tar
    };
    let at_limit = globals(4);
    let over = globals(5);

    assert_eq!(t!(read_with(ArchiveBuilder::new(&at_limit[..])).await), 5);
    assert!(read_with(ArchiveBuilder::new(&over[..])).await.is_err());
    let unlimited = ArchiveBuilder::new(&over[..]).set_max_global_pax_extensions_size(u64::MAX);
    assert_eq!(t!(read_with(unlimited).await), 6);
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn total_extension_limit_includes_pax_and_gnu_bodies_without_padding() {
    let records = pax_record("comment", "note");
    let mut tar = Vec::new();
    push_pax_global(&mut tar, &records);
    push_pax(&mut tar, &records);
    push_file(&mut tar, "a", b"data");
    push_gnu_long(&mut tar, b'L', "name");
    push_gnu_long(&mut tar, b'K', "link");
    push_member(&mut tar, EntryType::Symlink);
    let total = 2 * records.len() as u64 + 10; // Both GNU names include a NUL.
    let limited = |bytes| ArchiveBuilder::new(&tar[..]).set_max_total_extension_size(bytes);
    assert_eq!(t!(read_with(limited(total)).await), 3);

    let archive = limited(total - 1).build();
    let mut entries = t!(archive.clone().entries());
    t!(entries.next().await.unwrap());
    t!(entries.next().await.unwrap());
    assert!(entries.next().await.unwrap().is_err());
    assert!(entries.next().await.is_none());
    drop(entries);
    assert_eq!(archive.into_inner().unwrap().len(), tar.len() - 9 * BLOCK);

    let mut raw = t!(limited(total - 1).build().entries_raw());
    for _ in 0..4 {
        t!(raw.next().await.unwrap());
    }
    assert!(raw.next().await.unwrap().is_err());
    assert!(raw.next().await.is_none());

    let mut empty = Vec::new();
    push_pax_global(&mut empty, &[]);
    let no_extensions = ArchiveBuilder::new(&empty[..]).set_max_total_extension_size(0);
    assert!(read_with(no_extensions).await.is_err());
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn physical_entry_limit_counts_hidden_headers_and_skips_zero_blocks() {
    let mut tar = vec![0; BLOCK];
    push_pax(&mut tar, &pax_record("comment", "note"));
    push_file(&mut tar, "a", b"body");
    tar.extend(repeat_n(0, BLOCK * 2));
    let limited = |count| {
        ArchiveBuilder::new(&tar[..])
            .set_ignore_zeros(true)
            .set_max_physical_entries(count)
    };
    assert_eq!(t!(read_with(limited(2)).await), 1);
    assert!(read_with(limited(1)).await.is_err());
    let mut raw = t!(limited(1).build().entries_raw());
    t!(raw.next().await.unwrap());
    assert!(raw.next().await.unwrap().is_err());
    assert!(raw.next().await.is_none());
    assert!(read_with(limited(0)).await.is_err());
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn paths_too_long_for_the_os_create_no_directories() {
    let mut tar = Vec::new();
    push_gnu_long(&mut tar, b'L', &format!("{}file", "a/".repeat(20_000)));
    push_file(&mut tar, "from-header", b"");
    tar.extend(repeat_n(0u8, BLOCK * 2));

    let td = t!(TempBuilder::new().prefix("async-tar").tempdir());
    assert!(Archive::new(&tar[..]).unpack(td.path()).await.is_err());
    assert!(t!(std_fs::read_dir(td.path())).next().is_none());
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn names_with_a_nul_are_rejected() {
    let mut pax_path = Vec::new();
    push_pax(&mut pax_path, &pax_record("path", "safe.txt\0evil.txt"));
    push_member(&mut pax_path, EntryType::Regular);

    let mut pax_link = Vec::new();
    push_pax(&mut pax_link, &pax_record("linkpath", "safe.txt\0evil.txt"));
    push_member(&mut pax_link, EntryType::Symlink);

    let mut gnu_name = Vec::new();
    push_gnu_long(&mut gnu_name, b'L', "safe.txt\0evil.txt");
    push_member(&mut gnu_name, EntryType::Regular);

    let mut gnu_link = Vec::new();
    push_gnu_long(&mut gnu_link, b'K', "safe.txt\0evil.txt");
    push_member(&mut gnu_link, EntryType::Symlink);

    for tar in [pax_path, pax_link, gnu_name, gnu_link] {
        let mut entries = t!(Archive::new(&tar[..]).entries());
        assert!(entries.next().await.unwrap().is_err());
    }
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn truncated_member_reads_fail() {
    let mut header = Header::new_ustar();
    t!(header.set_path("truncated.bin"));
    header.set_size(4096);
    header.set_cksum();
    let mut tar = header.as_bytes().to_vec();
    tar.extend([b'A'; 600]);

    let mut entries = t!(Archive::new(&tar[..]).entries());
    let mut entry = t!(entries.next().await.unwrap());
    let mut data = Vec::new();
    let err = entry.read_to_end(&mut data).await.unwrap_err();
    assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn failed_long_name_append_leaves_no_long_name() {
    let mut ar = Builder::new(Vec::new());
    let mut header = Header::new_gnu();
    header.set_size(0);
    let rejected = format!("../{}", "a".repeat(200));
    assert!(
        ar.append_data(&mut header, &rejected, &[][..])
            .await
            .is_err()
    );

    let mut header = Header::new_gnu();
    header.set_size(0);
    t!(ar.append_data(&mut header, "innocent.txt", &[][..]).await);
    let tar = t!(ar.into_inner().await);

    let entries = read_entries(&tar[..]).await;
    assert_eq!(entries, [(b"innocent.txt".to_vec(), Vec::new())]);
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
#[cfg(unix)]
async fn unpacked_modes_are_masked() {
    use std::os::unix::fs::PermissionsExt;

    let mut ar = Builder::new(Vec::new());
    for (path, entry_type) in [
        ("dir", EntryType::Directory),
        ("dir/file", EntryType::Regular),
    ] {
        let mut header = Header::new_gnu();
        header.set_entry_type(entry_type);
        header.set_mode(0o777);
        header.set_size(0);
        t!(ar.append_data(&mut header, path, &[][..]).await);
    }
    let tar = t!(ar.into_inner().await);
    let modes = |td: &TempDir| {
        ["dir", "dir/file"].map(|path| {
            let meta = t!(std_fs::metadata(td.path().join(path)));
            meta.permissions().mode() & 0o777
        })
    };

    for (mask, expected) in [(None, 0o755), (Some(0), 0o777), (Some(0o077), 0o700)] {
        let td = t!(TempBuilder::new().prefix("async-tar").tempdir());
        let mut builder = ArchiveBuilder::new(&tar[..]);
        if let Some(mask) = mask {
            builder = builder.set_mask(mask);
        }
        t!(builder.build().unpack(td.path()).await);
        assert_eq!(modes(&td), [expected; 2], "mask {mask:?}");
    }

    let td = t!(TempBuilder::new().prefix("async-tar").tempdir());
    let mut entries = t!(Archive::new(&tar[..]).entries());
    while let Some(entry) = entries.next().await {
        let mut entry = t!(entry);
        entry.set_mask(0o077);
        t!(entry.unpack_in(td.path()).await);
    }
    assert_eq!(modes(&td), [0o700; 2]);
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
#[cfg(windows)]
async fn names_windows_reserves_are_rejected_on_windows() {
    let names = [
        "file.txt:hidden",
        "a/C:x/evil.txt",
        "NUL",
        "a/con",
        "aux ",
        "COM1",
        "lpt9",
        "CONIN$",
    ];
    for name in names {
        let mut tar = Vec::new();
        push_pax(&mut tar, &pax_record("path", name));
        push_file(&mut tar, "placeholder", b"data");
        tar.extend(repeat_n(0u8, BLOCK * 2));

        let td = t!(TempBuilder::new().prefix("async-tar").tempdir());
        assert!(
            Archive::new(&tar[..]).unpack(td.path()).await.is_err(),
            "{name}"
        );
        assert!(t!(std_fs::read_dir(td.path())).next().is_none(), "{name}");
    }
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn unpacked_files_are_complete_when_unpack_returns() {
    let data: Vec<u8> = (0..16 << 20).map(|i: u32| (i % 251) as u8).collect();
    let mut header = Header::new_gnu();
    t!(header.set_path("big.bin"));
    header.set_size(data.len() as u64);
    header.set_mtime(1_000_000_000);
    header.set_mode(0o644);
    header.set_cksum();
    let mut tar = Vec::new();
    push_block(&mut tar, header.as_bytes());
    push_block(&mut tar, &data);
    tar.extend(repeat_n(0u8, BLOCK * 2));

    let td = t!(TempBuilder::new().prefix("async-tar").tempdir());
    t!(Archive::new(&tar[..]).unpack(td.path()).await);

    let path = td.path().join("big.bin");
    assert!(t!(std_fs::read(&path)) == data);
    let expected = UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    assert_eq!(t!(t!(std_fs::metadata(&path)).modified()), expected);
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn unpack_writes_the_files_before_a_corrupt_header() {
    let mut tar = Vec::new();
    push_file(&mut tar, "first.txt", b"first\n");
    push_file(&mut tar, "second.txt", b"second\n");
    push_block(&mut tar, &[1; BLOCK]);
    tar.extend(repeat_n(0u8, BLOCK * 2));

    let td = t!(TempBuilder::new().prefix("async-tar").tempdir());
    assert!(Archive::new(&tar[..]).unpack(td.path()).await.is_err());

    assert_eq!(t!(std_fs::read(td.path().join("first.txt"))), b"first\n");
    assert_eq!(t!(std_fs::read(td.path().join("second.txt"))), b"second\n");
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn append_dir_all_archives_every_entry_of_a_large_directory() {
    let td = t!(TempBuilder::new().prefix("async-tar").tempdir());
    let count = 2 * 4096 + 1;
    for i in 0..count {
        t!(std_fs::write(td.path().join(format!("{i:05}")), b""));
    }

    let mut ar = Builder::new(Vec::new());
    t!(ar.append_dir_all("dir", td.path()).await);
    let tar = t!(ar.into_inner().await);

    let entries = read_entries(&tar[..]).await;
    assert_eq!(entries.len(), count + 1);
}

async fn is_rejected(tar: &[u8]) -> bool {
    let mut entries = t!(Archive::new(tar).entries());
    while let Some(entry) = entries.next().await {
        if entry.is_err() {
            return true;
        }
    }
    false
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn gnu_tar_volume_label_reads() {
    let mut label = Header::new_old();
    t!(label.set_path("VOL1"));
    label.set_entry_type(EntryType::new(b'V'));
    label.as_mut_bytes()[124..136].fill(0);
    label.set_cksum();

    let mut tar = Vec::new();
    push_block(&mut tar, label.as_bytes());
    push_member(&mut tar, EntryType::Regular);

    let td = t!(TempBuilder::new().prefix("async-tar").tempdir());
    t!(Archive::new(&tar[..]).unpack(td.path()).await);
    assert!(td.path().join("from-header").exists());
    assert!(!td.path().join("VOL1").exists());
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn base256_size_beyond_64_bits_is_rejected() {
    let build = |size: [u8; 12]| {
        let mut header = Header::new_gnu();
        t!(header.set_path("a"));
        header.as_mut_bytes()[124..136].copy_from_slice(&size);
        header.set_cksum();
        let mut tar = Vec::new();
        push_block(&mut tar, header.as_bytes());
        push_block(&mut tar, &[b'x'; BLOCK]);
        tar.extend(repeat_n(0u8, BLOCK * 2));
        tar
    };

    let too_large = build([0x80, 0, 0, 1, 0, 0, 0, 0, 0, 0, 2, 0]);
    assert!(is_rejected(&too_large).await);

    let flag_with_bits = build([0x81, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 0]);
    assert!(is_rejected(&flag_with_bits).await);

    let fits = build([0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 0]);
    assert_eq!(read_entries(&fits[..]).await[0].1.len(), BLOCK);
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn signed_or_unterminated_size_is_rejected() {
    let build = |size: &[u8; 12]| {
        let mut header = Header::new_gnu();
        t!(header.set_path("a"));
        header.as_mut_bytes()[124..136].copy_from_slice(size);
        header.set_cksum();
        let mut tar = Vec::new();
        push_block(&mut tar, header.as_bytes());
        push_block(&mut tar, &[b'x'; 10]);
        tar.extend(repeat_n(0u8, BLOCK * 2));
        tar
    };

    assert!(is_rejected(&build(b"000000000012")).await);
    assert!(is_rejected(&build(b"+0000000012\0")).await);
    assert_eq!(
        read_entries(&build(b"00000000012 ")[..]).await[0].1.len(),
        10
    );
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn pax_numbers_must_be_plain_decimal() {
    for size in ["+512", "0777"] {
        let mut tar = Vec::new();
        push_pax(&mut tar, &pax_record("size", size));
        push_member(&mut tar, EntryType::Regular);
        assert!(is_rejected(&tar).await, "{size}");
    }

    let mut tar = Vec::new();
    push_pax(&mut tar, &pax_record("size", "0"));
    push_member(&mut tar, EntryType::Regular);
    assert_eq!(read_entries(&tar[..]).await.len(), 1);
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn unknown_magic_version_is_rejected() {
    for (magic, version) in [(b"ustar\0", b"01"), (b"ustar ", b"00")] {
        let mut header = Header::new_ustar();
        t!(header.set_path("a"));
        header.set_size(0);
        header.as_mut_bytes()[257..263].copy_from_slice(magic);
        header.as_mut_bytes()[263..265].copy_from_slice(version);
        header.set_cksum();

        let mut tar = Vec::new();
        push_block(&mut tar, header.as_bytes());
        tar.extend(repeat_n(0u8, BLOCK * 2));
        assert!(is_rejected(&tar).await);
    }
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn unknown_entry_types_are_rejected() {
    for typeflag in *b"ZND" {
        let mut header = Header::new_gnu();
        t!(header.set_path("unknown"));
        header.set_entry_type(EntryType::new(typeflag));
        header.set_size(5);
        header.set_cksum();

        let mut tar = Vec::new();
        push_block(&mut tar, header.as_bytes());
        push_block(&mut tar, b"hello");
        tar.extend(repeat_n(0u8, BLOCK * 2));
        assert!(is_rejected(&tar).await, "{}", typeflag as char);
    }
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn pax_header_in_v7_archive_is_rejected() {
    let mut v7 = Header::new_old();
    t!(v7.set_path("a"));
    v7.set_size(0);
    v7.set_cksum();

    let mut tar = Vec::new();
    push_block(&mut tar, v7.as_bytes());
    push_pax(&mut tar, &pax_record("path", "renamed"));
    push_member(&mut tar, EntryType::Regular);
    assert!(is_rejected(&tar).await);

    let mut tar = Vec::new();
    push_block(&mut tar, v7.as_bytes());
    push_block(&mut tar, v7.as_bytes());
    tar.extend(repeat_n(0u8, BLOCK * 2));
    assert_eq!(read_entries(&tar[..]).await.len(), 2);
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn gnu_long_name_without_nul_is_rejected() {
    for (typeflag, body) in [(b'L', &b"name"[..]), (b'K', b"target"), (b'L', b"")] {
        let mut long = Header::new_gnu();
        t!(long.set_path("././@LongLink"));
        long.set_entry_type(EntryType::new(typeflag));
        long.set_size(body.len() as u64);
        long.set_cksum();

        let mut tar = Vec::new();
        push_block(&mut tar, long.as_bytes());
        if !body.is_empty() {
            push_block(&mut tar, &[body, b"-rest"].concat());
        }
        push_member(&mut tar, EntryType::Symlink);
        assert!(is_rejected(&tar).await, "{}", typeflag as char);
    }
}

fn push_pax_global(tar: &mut Vec<u8>, records: &[u8]) {
    let mut g = Header::new_ustar();
    t!(g.set_path("GlobalHead"));
    g.set_entry_type(EntryType::new(b'g'));
    g.set_size(records.len() as u64);
    g.set_cksum();
    push_block(tar, g.as_bytes());
    push_block(tar, records);
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn pax_global_size_path_or_linkpath_is_rejected() {
    for (key, value) in [("size", "512"), ("path", "global-name"), ("linkpath", "x")] {
        let mut tar = Vec::new();
        push_pax_global(&mut tar, &pax_record(key, value));
        push_member(&mut tar, EntryType::Regular);
        assert!(is_rejected(&tar).await, "{key}");
    }

    let comment = pax_record("comment", "0123abcd");
    let mut tar = Vec::new();
    push_pax_global(&mut tar, &comment);
    push_member(&mut tar, EntryType::Regular);
    let mut entries = t!(Archive::new(&tar[..]).entries());
    let mut global = t!(entries.next().await.unwrap());
    let records = t!(global.pax_extensions().await).unwrap();
    let keys: Vec<_> = records.map(|r| t!(r).key_bytes().to_vec()).collect();
    assert_eq!(keys, [b"comment".to_vec()]);
    assert_eq!(
        &*t!(entries.next().await.unwrap()).path_bytes(),
        b"from-header"
    );
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn newline_in_pax_path_is_rejected() {
    for (key, entry_type) in [
        ("path", EntryType::Regular),
        ("linkpath", EntryType::Symlink),
    ] {
        let mut tar = Vec::new();
        push_pax(&mut tar, &pax_record(key, "a\nb"));
        push_member(&mut tar, entry_type);
        assert!(is_rejected(&tar).await, "{key}");
    }
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn drive_letter_name_is_rejected() {
    let mut header = Header::new_gnu();
    header.as_mut_bytes()[..15].copy_from_slice(b"C:/drive-letter");
    header.set_size(0);
    header.set_cksum();

    let mut tar = Vec::new();
    push_block(&mut tar, header.as_bytes());
    tar.extend(repeat_n(0u8, BLOCK * 2));
    assert!(is_rejected(&tar).await);
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn link_named_like_directory_is_rejected() {
    for (name, entry_type) in [
        (&b"link/"[..], EntryType::Symlink),
        (b"b/", EntryType::Link),
        (b".", EntryType::Symlink),
    ] {
        let mut header = Header::new_gnu();
        header.as_mut_bytes()[..name.len()].copy_from_slice(name);
        header.set_entry_type(entry_type);
        t!(header.set_link_name("target"));
        header.set_size(0);
        header.set_cksum();

        let mut tar = Vec::new();
        push_block(&mut tar, header.as_bytes());
        tar.extend(repeat_n(0u8, BLOCK * 2));
        assert!(is_rejected(&tar).await, "{}", String::from_utf8_lossy(name));
    }
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn link_target_not_utf8_is_rejected() {
    let mut in_header = Vec::new();
    let mut header = Header::new_gnu();
    t!(header.set_path("link"));
    header.set_entry_type(EntryType::Symlink);
    header.as_mut_bytes()[157..161].copy_from_slice(b"caf\xe9");
    header.set_size(0);
    header.set_cksum();
    push_block(&mut in_header, header.as_bytes());
    in_header.extend(repeat_n(0u8, BLOCK * 2));

    let mut in_pax = Vec::new();
    push_pax(&mut in_pax, b"17 linkpath=caf\xe9\n");
    push_member(&mut in_pax, EntryType::Symlink);

    for tar in [in_header, in_pax] {
        assert!(is_rejected(&tar).await);
    }
}

#[cfg_attr(feature = "runtime-smol", macro_rules_attribute::apply(smol_macros::test!))]
#[cfg_attr(feature = "runtime-tokio", tokio::test)]
async fn pax_global_header_name_makes_no_directories() {
    let comment = pax_record("comment", "label");
    let mut global = Header::new_ustar();
    t!(global.set_path("tmp/GlobalHead.1.1"));
    global.set_entry_type(EntryType::new(b'g'));
    global.set_size(comment.len() as u64);
    global.set_cksum();

    let mut tar = Vec::new();
    push_block(&mut tar, global.as_bytes());
    push_block(&mut tar, &comment);
    push_member(&mut tar, EntryType::Regular);

    let td = t!(TempBuilder::new().prefix("async-tar").tempdir());
    t!(Archive::new(&tar[..]).unpack(td.path()).await);
    assert!(td.path().join("from-header").exists());
    assert!(!td.path().join("tmp").exists());
}
