//! What a consensus snapshot is read from and received into.
//!
//! A catalog's snapshot is one file. A shard's is a manifest and its parts
//! (other names of the shard's run files, see the engine's checkpoints):
//! sent to a replica it is one stream, the files one after another, which
//! [`Parts`] reads as if they were one file. A snapshot being received
//! ([`Receiving`]) is written back into such files as it arrives: each
//! part once, to the file the stores then map.

use std::io::SeekFrom;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::{ready, Context, Poll};

use tokio::fs::File;
use tokio::io::{AsyncRead, AsyncSeek, AsyncWrite, ReadBuf};

/// A snapshot's bytes.
pub enum SnapshotData {
    /// Several files read as one.
    Parts(Parts),
    /// A stream written into the files it is made of.
    Receiving(Receiving),
}

/// A snapshot being received: the manifest (or, for a catalog, the whole
/// image) goes to one file, and each part that follows it to a file of
/// its own in a directory. What is where is read from the stream as it
/// passes: the head gives the manifest's length, the list at the
/// manifest's end the parts'. (Received into one file and taken apart
/// afterwards, a shard was written twice by the node that needed it.)
pub struct Receiving {
    /// The manifest's (or image's) file.
    data: PathBuf,
    dir: PathBuf,
    /// The manifest's file, then the parts' (once their list has passed).
    files: Vec<(File, u64, u64)>,
    pos: u64,
    seeking: Option<usize>,
    at: Option<usize>,
    /// The stream's head, and how much of it has passed.
    head: [u8; saltydb_core::SNAPSHOT_STREAM_HEAD],
    head_have: usize,
    /// Where the list of parts begins and the manifest ends, the list, and
    /// how much of it has passed.
    manifest: Option<(u64, u64)>,
    list: Vec<u8>,
    list_have: usize,
    listed: bool,
    /// The file a flush is at.
    flushing: usize,
}

/// Files read one after another as one stream.
pub struct Parts {
    /// Each file, where it starts in the stream, and the bytes it gives.
    files: Vec<(File, u64, u64)>,
    total: u64,
    pos: u64,
    /// The file a seek is under way on.
    seeking: Option<usize>,
    /// The file that stands at `pos` (its own position matching).
    at: Option<usize>,
}

impl SnapshotData {
    /// The snapshot whose file (a catalog's image, or a shard's manifest)
    /// is at `data`, its parts in the directory `parts`. Every file is
    /// opened now: a snapshot replaced while it is being sent can still be
    /// read to its end.
    pub fn open(data: &Path, parts: &Path) -> std::io::Result<SnapshotData> {
        let files: Vec<(PathBuf, u64)> = saltydb_core::snapshot_files(data, parts).map_err(std::io::Error::other)?;
        let mut out = Vec::with_capacity(files.len());
        let mut start = 0;
        for (path, len) in files {
            out.push((File::from_std(std::fs::File::open(path)?), start, len));
            start += len;
        }
        Ok(SnapshotData::Parts(Parts { files: out, total: start, pos: 0, seeking: None, at: None }))
    }

    /// A snapshot to receive: its manifest (or whole image) into the new
    /// file `data`, its parts into the directory `parts`.
    pub fn receive(data: &Path, parts: &Path) -> std::io::Result<SnapshotData> {
        let file = std::fs::OpenOptions::new().create(true).truncate(true).read(true).write(true).open(data)?;
        Ok(SnapshotData::Receiving(Receiving {
            data: data.to_path_buf(),
            dir: parts.to_path_buf(),
            files: vec![(File::from_std(file), 0, u64::MAX)],
            pos: 0,
            seeking: None,
            at: None,
            head: [0; saltydb_core::SNAPSHOT_STREAM_HEAD],
            head_have: 0,
            manifest: None,
            list: Vec::new(),
            list_have: 0,
            listed: false,
            flushing: 0,
        }))
    }

    /// The directory a snapshot being received puts its parts in.
    pub fn parts_dir(&self) -> Option<&Path> {
        match self {
            SnapshotData::Receiving(r) => Some(&r.dir),
            SnapshotData::Parts(_) => None,
        }
    }

    /// The file a snapshot being received puts its manifest (or image) in.
    pub fn data_path(&self) -> Option<&Path> {
        match self {
            SnapshotData::Receiving(r) => Some(&r.data),
            SnapshotData::Parts(_) => None,
        }
    }

    /// Everything written is on disk.
    pub async fn sync_all(&self) -> std::io::Result<()> {
        if let SnapshotData::Receiving(r) = self {
            for (f, ..) in &r.files {
                f.sync_all().await?;
            }
        }
        Ok(())
    }
}

impl Receiving {
    /// Notes the bytes written at `pos` where they are the head or the
    /// list of parts, and opens the parts' files once the list is whole.
    fn passed(&mut self, pos: u64, bytes: &[u8]) -> std::io::Result<()> {
        let end = pos + bytes.len() as u64;
        let head = self.head.len() as u64;
        if pos < head {
            let n = ((head - pos) as usize).min(bytes.len());
            self.head[pos as usize..pos as usize + n].copy_from_slice(&bytes[..n]);
            if pos as usize <= self.head_have {
                self.head_have = self.head_have.max(pos as usize + n);
            }
            if self.head_have == self.head.len() && self.manifest.is_none() {
                self.manifest = saltydb_core::snapshot_stream_manifest(&self.head);
                if let Some((list, end)) = self.manifest {
                    self.list = vec![0; (end - list) as usize];
                    self.files[0].2 = end;
                }
            }
        }
        let Some((list, list_end)) = self.manifest else { return Ok(()) };
        if end > list && pos < list_end {
            let (from, to) = (pos.max(list), end.min(list_end));
            self.list[(from - list) as usize..(to - list) as usize]
                .copy_from_slice(&bytes[(from - pos) as usize..(to - pos) as usize]);
            if (from - list) as usize <= self.list_have {
                self.list_have = self.list_have.max((to - list) as usize);
            }
        }
        if self.list_have == self.list.len() && !self.listed {
            self.listed = true;
            std::fs::create_dir_all(&self.dir)?;
            let mut start = list_end;
            for (path, len) in
                saltydb_core::snapshot_stream_parts(&self.list, &self.dir).map_err(std::io::Error::other)?
            {
                // (Lengths that do not add up to a stream's are no list of
                // parts: the positions after them wrapped round.)
                let Some(end) = start.checked_add(len) else {
                    let long = "a snapshot whose parts are longer than any stream";
                    return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, long));
                };
                self.files.push((File::from_std(std::fs::File::create(path)?), start, len));
                start = end;
            }
        }
        Ok(())
    }
}

impl AsyncWrite for Receiving {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        let me = &mut *self;
        loop {
            if let Some(i) = me.seeking {
                ready!(Pin::new(&mut me.files[i].0).poll_complete(cx))?;
                me.seeking = None;
                me.at = Some(i);
            }
            if buf.is_empty() {
                return Poll::Ready(Ok(0));
            }
            // The file the position is in, and how much of it is left.
            // (Up to the end of the head first: it says where the manifest
            // ends. A stream that is not a shard's snapshot is one file.)
            let head = me.head.len() as u64;
            let (i, left) = if me.head_have < me.head.len() && me.pos < head {
                (0, head - me.pos)
            } else {
                let i = me.files.partition_point(|(_, start, len)| start.saturating_add(*len) <= me.pos);
                match me.files.get(i) {
                    Some((_, start, len)) => (i, start.saturating_add(*len) - me.pos),
                    None => {
                        return Poll::Ready(Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidData,
                            "a snapshot written past its parts, or before their list",
                        )))
                    }
                }
            };
            let (file, start, _) = &mut me.files[i];
            if me.at != Some(i) {
                ready!(Pin::new(&mut *file).poll_complete(cx))?;
                Pin::new(&mut *file).start_seek(SeekFrom::Start(me.pos - *start))?;
                me.seeking = Some(i);
                me.at = None;
                continue;
            }
            let take = usize::try_from(left).unwrap_or(usize::MAX).min(buf.len());
            let n = ready!(Pin::new(&mut *file).poll_write(cx, &buf[..take]))?;
            if n == 0 {
                return Poll::Ready(Err(std::io::ErrorKind::WriteZero.into()));
            }
            let pos = me.pos;
            me.pos += n as u64;
            if n as u64 == left {
                me.at = None;
            }
            me.passed(pos, &buf[..n])?;
            return Poll::Ready(Ok(n));
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        let me = &mut *self;
        while me.flushing < me.files.len() {
            ready!(Pin::new(&mut me.files[me.flushing].0).poll_flush(cx))?;
            me.flushing += 1;
        }
        me.flushing = 0;
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        self.poll_flush(cx)
    }
}

impl AsyncSeek for Receiving {
    fn start_seek(mut self: Pin<&mut Self>, to: SeekFrom) -> std::io::Result<()> {
        let pos = match to {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
            SeekFrom::End(_) => None,
        };
        self.pos = pos.ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "a snapshot being received is written from its start")
        })?;
        self.at = None;
        Ok(())
    }

    fn poll_complete(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<u64>> {
        Poll::Ready(Ok(self.pos))
    }
}

impl AsyncRead for Parts {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        let me = &mut *self;
        loop {
            if let Some(i) = me.seeking {
                ready!(Pin::new(&mut me.files[i].0).poll_complete(cx))?;
                me.seeking = None;
                me.at = Some(i);
            }
            if me.pos >= me.total || buf.remaining() == 0 {
                return Poll::Ready(Ok(()));
            }
            // The file the position is in (files of no bytes are passed over).
            let i = me.files.partition_point(|(_, start, len)| start + len <= me.pos);
            let (file, start, len) = &mut me.files[i];
            if me.at != Some(i) {
                // Whatever was under way on the file ends before it is moved.
                ready!(Pin::new(&mut *file).poll_complete(cx))?;
                Pin::new(&mut *file).start_seek(SeekFrom::Start(me.pos - *start))?;
                me.seeking = Some(i);
                me.at = None;
                continue;
            }
            let left = usize::try_from(*start + *len - me.pos).unwrap_or(usize::MAX);
            let mut part = buf.take(left);
            let from = part.filled().as_ptr();
            ready!(Pin::new(&mut *file).poll_read(cx, &mut part))?;
            // (In every build: `assume_init` below holds only for a read
            // that filled the buffer it was given.)
            assert_eq!(from, part.filled().as_ptr(), "the read gave back another buffer");
            let n = part.filled().len();
            if n == 0 {
                return Poll::Ready(Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "a part of the snapshot is shorter than it was",
                )));
            }
            // SAFETY: the file's read put `n` bytes at the start of the
            // unfilled part of `buf` (`part` is a view of it).
            unsafe { buf.assume_init(n) };
            buf.advance(n);
            me.pos += n as u64;
            if me.pos == *start + *len {
                me.at = None;
            }
            return Poll::Ready(Ok(()));
        }
    }
}

impl AsyncSeek for Parts {
    fn start_seek(mut self: Pin<&mut Self>, to: SeekFrom) -> std::io::Result<()> {
        let pos = match to {
            SeekFrom::Start(n) => Some(n),
            SeekFrom::End(d) => self.total.checked_add_signed(d),
            SeekFrom::Current(d) => self.pos.checked_add_signed(d),
        };
        self.pos =
            pos.ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "a position before the start"))?;
        // The files are moved when the next read finds where it is.
        self.at = None;
        Ok(())
    }

    fn poll_complete(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<std::io::Result<u64>> {
        Poll::Ready(Ok(self.pos))
    }
}

fn read_only() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::Unsupported, "a snapshot built here is not written to")
}

impl AsyncRead for SnapshotData {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            SnapshotData::Receiving(_) => Poll::Ready(Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "a snapshot being received is not read",
            ))),
            SnapshotData::Parts(p) => Pin::new(p).poll_read(cx, buf),
        }
    }
}

impl AsyncSeek for SnapshotData {
    fn start_seek(self: Pin<&mut Self>, to: SeekFrom) -> std::io::Result<()> {
        match self.get_mut() {
            SnapshotData::Receiving(r) => Pin::new(r).start_seek(to),
            SnapshotData::Parts(p) => Pin::new(p).start_seek(to),
        }
    }

    fn poll_complete(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<u64>> {
        match self.get_mut() {
            SnapshotData::Receiving(r) => Pin::new(r).poll_complete(cx),
            SnapshotData::Parts(p) => Pin::new(p).poll_complete(cx),
        }
    }
}

impl AsyncWrite for SnapshotData {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            SnapshotData::Receiving(r) => Pin::new(r).poll_write(cx, buf),
            SnapshotData::Parts(_) => Poll::Ready(Err(read_only())),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            SnapshotData::Receiving(r) => Pin::new(r).poll_flush(cx),
            SnapshotData::Parts(_) => Poll::Ready(Ok(())),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            SnapshotData::Receiving(r) => Pin::new(r).poll_shutdown(cx),
            SnapshotData::Parts(_) => Poll::Ready(Ok(())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncSeekExt};

    /// A shard's snapshot read as one stream and written through the
    /// receiving side, in pieces of any size and with stretches sent
    /// again, comes out as the same manifest and the same parts; a stream
    /// that is not a shard's snapshot stays one file.
    #[test]
    fn a_stream_is_received_into_its_files() {
        use saltydb_core::{CellValue, CellWrite, Database, DatabaseConfig, ElementType, Op};
        use tokio::io::AsyncWriteExt;
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = DatabaseConfig::in_dir("Sent", dir.path().join("data"));
        cfg.storage.sync_mode = saltydb_core::config::SyncMode::Never;
        let db = Database::open(cfg).unwrap();
        let mut ops = vec![Op::CreateDimension { name: "Rows".into() }, Op::CreateDimension { name: "Cols".into() }];
        for (d, n) in [("Rows", 400), ("Cols", 200)] {
            for i in 0..n {
                ops.push(Op::AddElement {
                    dimension: d.into(),
                    hierarchy: String::new(),
                    name: format!("{d}{i}"),
                    element_type: ElementType::Numeric,
                });
            }
        }
        ops.push(Op::CreateCube { name: "Sent".into(), dimensions: vec!["Rows".into(), "Cols".into()] });
        db.execute(ops).unwrap();
        let cube = db.model().cube("Sent").unwrap().clone();
        let at = |r: usize, c: usize| {
            db.model()
                .resolve(&cube, &[format!("Rows{r}").as_str().into(), format!("Cols{c}").as_str().into()])
                .unwrap()
        };
        let (rows, cols): (Vec<u32>, Vec<u32>) =
            ((0..400).map(|r| at(r, 0)[0]).collect(), (0..200).map(|c| at(0, c)[1]).collect());
        let cells = (0..80_000usize)
            .map(|i| CellWrite {
                coords: vec![rows[i / 200], cols[i % 200]],
                value: CellValue::Number(i as f64 * 0.5 + 1.0),
            })
            .collect();
        db.execute(vec![Op::WriteCells { cube: "Sent".into(), cells }]).unwrap();
        assert!(!cube.storage().1.is_empty(), "the cells should be in a sorted run");
        let (manifest, parts) = (dir.path().join("manifest"), dir.path().join("parts"));
        db.write_shard_snapshot(cube.shard(), &manifest, &parts).unwrap();
        let files = saltydb_core::snapshot_files(&manifest, &parts).unwrap();
        assert!(files.len() >= 2, "{files:?}");
        let take = |path: &Path, len: u64| std::fs::read(path).unwrap()[..len as usize].to_vec();
        let stream: Vec<u8> = files.iter().flat_map(|(p, n)| take(p, *n)).collect();

        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let mut seed = 0x9E37_79B9_7F4A_7C15u64;
        let mut rnd = |m: u64| {
            seed = saltydb_core::xorshift(seed);
            seed % m
        };
        let mut send = |stream: &[u8], to: &Path, to_parts: &Path, most: u64| {
            rt.block_on(async {
                let mut data = SnapshotData::receive(to, to_parts).unwrap();
                let mut pos = 0usize;
                while pos < stream.len() {
                    // (Now and then a stretch already sent is sent again.)
                    if pos > 0 && rnd(7) == 0 {
                        pos -= rnd((pos as u64).min(most * 2) + 1) as usize;
                    }
                    let n = (rnd(most) as usize + 1).min(stream.len() - pos);
                    data.seek(SeekFrom::Start(pos as u64)).await.unwrap();
                    data.write_all(&stream[pos..pos + n]).await.unwrap();
                    pos += n;
                }
                data.shutdown().await.unwrap();
                data.sync_all().await.unwrap();
            });
        };
        for (round, most) in [(0, 7u64), (1, 300), (2, 100_000), (3, 10_000_000)] {
            let (to, to_parts) =
                (dir.path().join(format!("received{round}")), dir.path().join(format!("received{round}.parts")));
            // (A few bytes at a time over the manifest only: it is the
            // boundaries that matter.)
            let upto = if most < 100 { files[0].1 as usize + 200 } else { stream.len() };
            send(&stream[..upto.min(stream.len())], &to, &to_parts, most);
            assert!(
                std::fs::read(&to).unwrap() == take(&files[0].0, files[0].1),
                "the manifest, pieces of up to {most}"
            );
            if upto >= stream.len() {
                let got = saltydb_core::snapshot_files(&to, &to_parts).unwrap();
                assert_eq!(got.len(), files.len());
                for ((a, n), (b, m)) in got.iter().zip(&files).skip(1) {
                    assert!(
                        n == m && std::fs::read(a).unwrap() == std::fs::read(b).unwrap(),
                        "{} with pieces of up to {most}",
                        b.display()
                    );
                }
            }
        }
        // Not a shard's snapshot: one file, whatever its length.
        let other: Vec<u8> = (0..70_000u32).map(|i| (i * 31 % 251) as u8).collect();
        let (to, to_parts) = (dir.path().join("image"), dir.path().join("image.parts"));
        send(&other, &to, &to_parts, 9_000);
        assert!(std::fs::read(&to).unwrap() == other);
        assert!(!to_parts.exists());
    }

    /// Regression (security L13): a snapshot stream whose list gives its
    /// parts lengths that add up past any stream's (the sums wrapped
    /// round, or stopped a debug build) is refused when its list has
    /// arrived.
    #[test]
    fn a_stream_whose_parts_are_longer_than_any_stream_is_refused() {
        use tokio::io::AsyncWriteExt;
        let checked = |mut bytes: Vec<u8>| {
            let crc = crc32fast::hash(&bytes);
            bytes.extend_from_slice(&crc.to_le_bytes());
            bytes
        };
        let stream = |lengths: &[u64]| {
            let mut list = (lengths.len() as u32).to_le_bytes().to_vec();
            for len in lengths {
                list.push(0);
                list.extend_from_slice(&0u64.to_le_bytes());
                list.extend_from_slice(&len.to_le_bytes());
            }
            let list = checked(list);
            let mut head = b"SDSNAP1\0".to_vec();
            head.extend_from_slice(&0u64.to_le_bytes());
            head.extend_from_slice(&(list.len() as u32).to_le_bytes());
            let mut stream = checked(head);
            stream.extend_from_slice(&list);
            stream
        };
        let dir = tempfile::tempdir().unwrap();
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let receive = |name: &str, stream: &[u8]| {
            let (to, parts) = (dir.path().join(name), dir.path().join(format!("{name}.parts")));
            rt.block_on(async {
                let mut data = SnapshotData::receive(&to, &parts).unwrap();
                data.write_all(stream).await?;
                data.shutdown().await
            })
            .map(|()| std::fs::read_dir(&parts).unwrap().count())
        };
        assert_eq!(receive("fits", &stream(&[3, 0, u64::MAX / 2])).unwrap(), 3);
        let refused = receive("wraps", &stream(&[u64::MAX / 2, 5, u64::MAX / 2 + 100])).unwrap_err();
        assert_eq!(refused.kind(), std::io::ErrorKind::InvalidData);
        assert!(refused.to_string().contains("longer than any stream"), "{refused}");
    }

    /// Files read as one give the bytes of each in turn, from any position
    /// and in reads of any size (the way a snapshot is sent: a seek, then a
    /// chunk).
    #[test]
    fn parts_read_as_one_file() {
        let dir = tempfile::tempdir().unwrap();
        let sizes = [5usize, 0, 70_000, 1, 33_333];
        let mut whole = Vec::new();
        let mut files = Vec::new();
        let mut start = 0u64;
        for (i, n) in sizes.iter().enumerate() {
            let bytes: Vec<u8> = (0..*n).map(|b| (b * 31 + i * 7) as u8).collect();
            let path = dir.path().join(format!("f{i}"));
            // (A file may be longer than the bytes it gives: a manifest
            // received with its parts behind it.)
            let mut on_disk = bytes.clone();
            if i == 0 {
                on_disk.extend_from_slice(b"beyond");
            }
            std::fs::write(&path, &on_disk).unwrap();
            files.push((File::from_std(std::fs::File::open(&path).unwrap()), start, *n as u64));
            start += *n as u64;
            whole.extend(bytes);
        }
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        rt.block_on(async {
            let mut data = SnapshotData::Parts(Parts { files, total: start, pos: 0, seeking: None, at: None });
            assert_eq!(data.seek(SeekFrom::End(0)).await.unwrap(), whole.len() as u64);
            data.seek(SeekFrom::Start(0)).await.unwrap();
            let mut all = Vec::new();
            data.read_to_end(&mut all).await.unwrap();
            assert!(all == whole);
            // Chunks from here and there, back and forth.
            let mut seed = 0x2545_F491_4F6C_DD1Du64;
            for _ in 0..200 {
                seed = saltydb_core::xorshift(seed);
                let from = (seed % (whole.len() as u64 + 1)) as usize;
                let want = ((seed >> 32) % 50_000) as usize;
                data.seek(SeekFrom::Start(from as u64)).await.unwrap();
                let mut buf = Vec::with_capacity(want);
                while buf.len() < want {
                    if data.read_buf(&mut buf).await.unwrap() == 0 {
                        break;
                    }
                }
                let end = whole.len().min(from + buf.len());
                assert!(
                    buf[..end - from] == whole[from..end] && (buf.len() >= want || from + buf.len() == whole.len()),
                    "{from} {want}"
                );
            }
        });
    }
}
