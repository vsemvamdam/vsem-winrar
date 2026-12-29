use super::*;
use std::cell::Cell;
use std::io::{Seek, SeekFrom};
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
    pub inner: R,
    pub control: Control,
    pub metadata_phase: Arc<AtomicBool>,
    pub left: u64,
}
impl<R: Read> Read for Input<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.control.check()?;
        if !self.metadata_phase.load(Relaxed) || buf.is_empty() {
            return self.inner.read(buf);
        }
        if self.left == 0 {
            return Err(io::Error::other("Превышен лимит чтения заголовков ZIP"));
        }
        let cap = self.left.min(buf.len() as u64) as usize;
        let n = self.inner.read(&mut buf[..cap])?;
        self.left -= n as u64;
        Ok(n)
    }
}
impl<R: Seek> Seek for Input<R> {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        self.control.check()?;
        self.inner.seek(pos)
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

// One extraction, one destination volume. A run of tiny files should not
// query the volume twice per member. Limit both bytes and file count.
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
        const SMALL: u64 = 64 << 10;
        if let Some(n) = size.filter(|&n| n <= SMALL) {
            // Charge a full slot even for an empty file. Leave extra room
            // for allocation rounding and metadata on top of the reserve.
            if self.0.get() == 0 {
                let free = available()?;
                space_check(free, n)?;
                if free < DISK_RESERVE + 2 * RECHECK {
                    return Ok(0);
                }
                self.0.set(RECHECK / SMALL);
            }
            self.0.set(self.0.get() - 1);
            return Ok(n);
        }
        self.reset();
        space_check(available()?, size.unwrap_or(0))?;
        Ok(0)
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
        budget.preflight(Some(123), ample).unwrap();
        assert!(budget.preflight(Some(65537), low).is_err());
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
    fn metadata_limit_does_not_disable_later_cancellation() {
        let p = Progress::default();
        let mut r = Input {
            inner: io::Cursor::new(b"sample"),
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
