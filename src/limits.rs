use super::*;
use std::cell::Cell;
use std::io::{BufRead, Seek, SeekFrom};
use std::time::{Duration, Instant};

// Separate the bytes retained as names, the work needed to walk a stream,
// and the bytes actually written. None is a bound on the process's RSS.
pub(crate) const NAME_BYTES: usize = 32 << 20;
pub(crate) const ZIP_METADATA: u64 = 256 << 20;
pub(crate) const LIST_SCAN: u64 = 8 << 30;
pub(crate) const PREVIEW_SCAN: u64 = 256 << 20;
pub(crate) const DISK_RESERVE: u64 = 16 << 20;
const RECHECK: u64 = 8 << 20;

pub(crate) fn charge_names(left: &mut usize, name: &str) -> Result<()> {
    *left = left
        .checked_sub(name.len())
        .context("Превышен лимит суммарной длины имён")?;
    Ok(())
}

#[derive(Clone)]
pub(crate) struct Control {
    progress: Progress,
    until: Option<Instant>,
}
impl Control {
    pub(crate) fn new(p: &Progress, timeout: Option<Duration>) -> Self {
        Self {
            progress: p.clone(),
            until: timeout.map(|d| Instant::now() + d),
        }
    }
    pub(crate) fn check(&self) -> io::Result<()> {
        self.progress.check()?;
        if self.until.is_some_and(|t| Instant::now() >= t) {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "Превышено время чтения архива",
            ));
        }
        Ok(())
    }
}

// Bound reads made by the ZIP parser before it hands back an index. Keep the
// cancellation check active after switching from metadata to payload reads.
pub(crate) struct Input<R> {
    pub inner: BufReader<R>,
    pub position: u64,
    pub control: Control,
    pub metadata_phase: Arc<AtomicBool>,
    pub left: u64,
}
impl<R: Read> Read for Input<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.control.check()?;
        let n = if self.metadata_phase.load(Relaxed) && !buf.is_empty() {
            if self.left == 0 {
                return Err(io::Error::other("Превышен лимит чтения заголовков ZIP"));
            }
            let cap = self.left.min(buf.len() as u64) as usize;
            let n = self.inner.read(&mut buf[..cap])?;
            self.left -= n as u64;
            n
        } else {
            self.inner.read(buf)?
        };
        self.position += n as u64;
        Ok(n)
    }
}
impl<R: Read + Seek> Seek for Input<R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.control.check()?;
        // ZIP seeks to each local header and data offset. An ordinary
        // BufReader::seek discards even the bytes already read ahead.
        if let SeekFrom::Start(target) = pos
            && let Some(skip) = target.checked_sub(self.position)
            && skip <= self.inner.buffer().len() as u64
        {
            self.inner.consume(skip as usize);
            self.position = target;
        } else if pos != SeekFrom::Current(0) {
            self.position = self.inner.seek(pos)?;
        }
        Ok(self.position)
    }
}

pub(crate) fn space_check(free: u64, needed: u64) -> io::Result<()> {
    if free.checked_sub(needed).is_none_or(|n| n < DISK_RESERVE) {
        return Err(io::Error::new(
            io::ErrorKind::StorageFull,
            "Недостаточно места на диске с учётом резерва 16 МиБ",
        ));
    }
    Ok(())
}

// Round up each file so a single check covers at most 8 MiB or 128 files.
fn disk_charge(size: u64) -> u64 {
    const SLOT: u64 = 64 << 10;
    size.max(1).div_ceil(SLOT) * SLOT
}

#[derive(Default)]
pub(crate) struct ExtractionSpace(Cell<u64>);
impl ExtractionSpace {
    pub(crate) fn reset(&self) {
        self.0.set(0);
    }

    pub(crate) fn preflight(
        &self,
        size: Option<u64>,
        available: impl FnOnce() -> io::Result<u64>,
    ) -> io::Result<u64> {
        let Some(n) = size.filter(|&n| n <= RECHECK) else {
            self.reset();
            let free = available()?;
            space_check(free, size.unwrap_or(0))?;
            return Ok(if size.is_some() && free >= DISK_RESERVE + 2 * RECHECK {
                RECHECK
            } else {
                0
            });
        };
        let charge = disk_charge(n);
        if self.0.get() < charge {
            self.reset();
            let free = available()?;
            space_check(free, n)?;
            if free < DISK_RESERVE + 2 * RECHECK {
                return Ok(0);
            }
            self.0.set(RECHECK);
        }
        self.0.set(self.0.get() - charge);
        Ok(n)
    }
}

// A preflight estimate can become stale. Recheck periodically, also for GZ/ZST
// streams whose decoded size isn't known in advance. Always propagate I/O errors.
pub(crate) struct DiskWriter<W> {
    writer: W,
    dir: PathBuf,
    progress: Progress,
    until_check: u64,
}
impl<W> DiskWriter<W> {
    pub(crate) fn new(writer: W, dir: &Path, progress: &Progress) -> Self {
        Self {
            writer,
            dir: dir.to_owned(),
            progress: progress.clone(),
            until_check: 0,
        }
    }

    pub(crate) fn prechecked(mut self, bytes: u64) -> Self {
        self.until_check = bytes.min(RECHECK);
        self
    }
}
impl<W: Write> Write for DiskWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.progress.check()?;
        if buf.is_empty() {
            return Ok(0);
        }
        if self.until_check == 0 {
            let free = fs4::available_space(&self.dir)?;
            space_check(free, buf.len() as u64)?;
            self.until_check = RECHECK.min(free - DISK_RESERVE);
        }
        let n = self
            .writer
            .write(&buf[..buf.len().min(self.until_check as usize)])?;
        self.until_check -= n as u64;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}
impl<W: Seek> Seek for DiskWriter<W> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.writer.seek(pos)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn extraction_space_rechecks_and_preserves_reserve() {
        let budget = ExtractionSpace::default();
        let ample = || Ok(DISK_RESERVE + 2 * RECHECK);
        let low = || Ok(DISK_RESERVE + 1);
        assert_eq!(budget.preflight(Some(1), low).unwrap(), 0);
        assert!(budget.preflight(Some(2), low).is_err());
        assert_eq!(budget.preflight(Some(4), ample).unwrap(), 4);
        for _ in 1..128 {
            assert_eq!(budget.preflight(Some(0), || panic!()).unwrap(), 0);
        }
        assert!(budget.preflight(Some(2), low).is_err());
        budget.preflight(Some(65537), ample).unwrap();
        for _ in 0..15 {
            budget.preflight(Some(512 << 10), || panic!()).unwrap();
        }
        assert!(budget.preflight(Some(512 << 10), low).is_err());
        assert!(budget.preflight(Some(2), low).is_err());
        assert_eq!(budget.preflight(Some(RECHECK + 1), ample).unwrap(), RECHECK);
        assert!(budget.preflight(Some(2), low).is_err());
        budget.preflight(Some(1), ample).unwrap();
        assert_eq!(budget.preflight(None, low).unwrap(), 0);
        assert!(budget.preflight(Some(2), low).is_err());
    }
    #[test]
    fn name_and_space_boundaries() {
        let mut left = 4;
        charge_names(&mut left, "abc").unwrap();
        charge_names(&mut left, "d").unwrap();
        assert!(charge_names(&mut left, "e").is_err());
        assert!(space_check(DISK_RESERVE + 5, 4).is_ok());
        assert!(space_check(DISK_RESERVE + 5, 5).is_ok());
        assert!(space_check(DISK_RESERVE + 5, 6).is_err());
        assert!(space_check(0, u64::MAX).is_err());
    }
    #[test]
    fn buffered_seeks_preserve_position_and_charge_only_reads() -> io::Result<()> {
        let mut r = Input {
            inner: BufReader::with_capacity(6, io::Cursor::new(b"abcdefghij")),
            position: 0,
            control: Control::new(&Progress::default(), None),
            metadata_phase: Arc::new(AtomicBool::new(true)),
            left: 4,
        };
        let mut byte = [0];
        for (offset, expected) in [(0, b'a'), (4, b'e'), (2, b'c'), (9, b'j')] {
            assert_eq!(r.seek(SeekFrom::Start(offset))?, offset);
            r.read_exact(&mut byte)?;
            assert_eq!(byte[0], expected);
            assert_eq!(r.stream_position()?, offset + 1);
        }
        assert_eq!(r.seek(SeekFrom::End(-2))?, 8);
        assert!(r.read(&mut byte).is_err());
        r.metadata_phase.store(false, Relaxed);
        assert_eq!(r.seek(SeekFrom::Current(-1))?, 7);
        r.read_exact(&mut byte)?;
        assert_eq!(byte, [b'h']);
        Ok(())
    }
    #[test]
    fn metadata_limit_does_not_disable_later_cancellation() {
        let p = Progress::default();
        let mut r = Input {
            inner: BufReader::new(io::Cursor::new(b"sample")),
            position: 0,
            control: Control::new(&p, None),
            metadata_phase: Arc::new(AtomicBool::new(true)),
            left: 2,
        };
        let mut b = [0; 4];
        assert_eq!(r.read(&mut b).unwrap(), 2);
        assert!(r.read(&mut b).is_err());
        r.metadata_phase.store(false, Relaxed);
        r.read_exact(&mut b).unwrap();
        p.cancelled.store(true, Relaxed);
        assert!(r.rewind().is_err());
        assert!(r.read(&mut b).is_err());
        assert!(
            Control::new(&Progress::default(), Some(Duration::ZERO))
                .check()
                .is_err()
        );
    }
}
