use super::*;
use limits::{Control, Input};
use std::time::Duration;
mod output;
mod rar;
use output::NewDir;
pub use output::RollbackFailure;

#[derive(Debug)]
pub struct TarListLimit;
impl std::fmt::Display for TarListLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Достигнут предел быстрого чтения списка TAR")
    }
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub name: String,
    pub size: Option<u64>,
    pub dir: bool,
}
impl Entry {
    fn new(name: &str, size: u64, dir: bool) -> Result<Self> {
        ensure!(!dir || size == 0, "Папка содержит данные файла: {name:?}");
        Ok(Self {
            name: safe(name)?,
            size: Some(size),
            dir,
        })
    }
}
enum Op<'a> {
    List,
    Check,
    Extract(&'a NewDir, Option<&'a str>),
    Preview(&'a str),
}
struct Visit<'a> {
    op: Op<'a>,
    rows: Vec<Entry>,
    buffer: Vec<u8>,
    names: HashSet<String>,
    data: Vec<u8>,
    hit: bool,
    count: u64,
    names_left: usize,
    scan_limit: u64,
    control: Control,
    progress: &'a Progress,
}
impl<'a> Visit<'a> {
    fn new(op: Op<'a>, progress: &'a Progress) -> Self {
        let (scan_limit, timeout) = match op {
            Op::Preview(_) => (limits::PREVIEW_SCAN, Some(Duration::from_secs(30))),
            Op::List => (limits::LIST_SCAN, Some(Duration::from_secs(120))),
            _ => (MAX_BYTES + (1 << 30), None),
        };
        Self {
            op,
            rows: Vec::new(),
            buffer: Vec::new(),
            names: HashSet::new(),
            data: vec![],
            hit: false,
            count: 0,
            names_left: limits::NAME_BYTES,
            scan_limit,
            control: Control::new(progress, timeout),
            progress,
        }
    }
    fn needed(&self, e: &Entry) -> bool {
        match self.op {
            Op::List => false,
            Op::Extract(_, Some(n)) | Op::Preview(n) => e.name == n,
            _ => true,
        }
    }
    fn visit(&mut self, entry: Entry, src: &mut dyn Read) -> Result<()> {
        self.visit_stream(entry, &mut Meter(src, self.progress))
    }
    fn admit(&mut self, entry: &Entry) -> Result<u64> {
        self.control.check()?;
        ensure!(self.names.len() < MAX_ITEMS, "Слишком много объектов");
        charge_names(&mut self.names_left, &entry.name)?;
        ensure!(
            self.names.insert(entry.name.to_lowercase()),
            "Повтор имени: {}",
            entry.name
        );
        let limit = MAX_BYTES - self.count;
        ensure!(
            entry.size.unwrap_or_default() <= limit,
            "Архив превышает лимит распаковки"
        );
        self.count += entry.size.unwrap_or(0);
        Ok(limit)
    }
    fn visit_stream(&mut self, entry: Entry, src: &mut dyn Read) -> Result<()> {
        let limit = self.admit(&entry)?;
        if self.needed(&entry) {
            self.hit = true;
            let mut copy = |out: &mut dyn Write, cap: u64| -> Result<()> {
                ensure!(
                    entry.size.unwrap_or(0) <= cap,
                    "Размер файла превышает лимит"
                );
                // Ask the codec for its final status even for empty entries.
                // Never write a byte past the selected output limit.
                let len = copy_checked(
                    src,
                    out,
                    entry.size.unwrap_or(cap),
                    &self.control,
                    &mut self.buffer,
                )?;
                ensure!(
                    entry.size.is_none_or(|n| n == len),
                    "Размер файла не совпадает с заголовком: {}",
                    entry.name
                );
                Ok(())
            };
            match self.op {
                Op::Preview(_) => {
                    ensure!(!entry.dir, "Выберите файл");
                    copy(&mut self.data, MAX_PREVIEW)?
                }
                Op::Extract(dir, _) => {
                    if entry.dir {
                        dir.directory(&entry.name)?
                    } else {
                        let mut out = dir.file(&entry, self.progress)?;
                        copy(&mut out, limit)?;
                        out.flush()?;
                    }
                }
                Op::Check if !entry.dir => copy(&mut io::sink(), limit)?,
                _ => {}
            }
        }
        if matches!(self.op, Op::List) {
            self.rows.push(entry);
        }
        Ok(())
    }
    fn tar(&mut self, stream: impl Read) -> Result<()> {
        // Count discarded members and metadata too when walking compressed TARs.
        let mut stream = Meter(stream, self.progress).take(self.scan_limit + 1);
        let result = self.read_tar(&mut stream);
        if stream.limit() == 0 {
            if matches!(self.op, Op::List) && self.scan_limit == limits::LIST_SCAN {
                return Err(anyhow::anyhow!("Превышен лимит чтения TAR")).context(TarListLimit);
            }
            bail!("Превышен лимит чтения TAR");
        }
        result
    }
    fn read_tar(&mut self, stream: impl Read) -> Result<()> {
        let mut a = tar::Archive::new(stream);
        for item in a.entries()? {
            let mut item = item?;
            let ty = item.header().entry_type();
            ensure!(
                ty.is_dir() || ty.is_file(),
                "Ссылки и специальные файлы TAR не поддерживаются"
            );
            let path = item.path_bytes();
            let name = std::str::from_utf8(&path)?;
            if ty.is_dir() && matches!(name, "." | "./") {
                ensure!(item.size() == 0, "Папка содержит данные файла: {name:?}");
                continue;
            }
            let e = Entry::new(name, item.size(), ty.is_dir())?;
            // The outer meter already includes the contents and padding.
            self.visit_stream(e, &mut item)?;
            if self.hit && matches!(self.op, Op::Preview(_)) {
                return Ok(());
            }
        }
        let mut stream = a.into_inner();
        // tar::Archive stops at the first zero block, or at EOF even if the
        // archive was cut off exactly between records. Require the second block.
        let mut end = [0; 512];
        stream
            .read_exact(&mut end)
            .context("Архив TAR оборван: нет конца архива")?;
        ensure!(end == [0; 512], "Повреждён конец архива TAR");
        io::copy(&mut stream, &mut io::sink())?;
        Ok(())
    }
    fn run(&mut self, path: &Path, pwd: &str) -> Result<()> {
        self.control.check()?;
        let file = BufReader::with_capacity(
            128 << 10,
            File::open(path).context("Не удалось открыть файл архива")?,
        );
        ensure!(file.get_ref().metadata()?.len() > 0, "Файл архива пуст");
        let format = Format::detect(path)?;
        let metadata_phase = Arc::new(AtomicBool::new(format == Format::Zip));
        let file = Input {
            inner: file,
            position: 0,
            control: self.control.clone(),
            metadata_phase: metadata_phase.clone(),
            left: limits::ZIP_METADATA,
        };
        match format {
            Format::Zip => {
                let mut a = ZipArchive::new(file).context("Не удалось прочитать ZIP")?;
                ensure!(a.len() <= MAX_ITEMS, "Слишком много файлов");
                a.validate_header_consistency()
                    .context("Заголовки ZIP не согласованы")?;
                metadata_phase.store(false, Relaxed);
                for i in 0..a.len() {
                    let e = {
                        let h = a.by_index_data(i)?;
                        ensure!(!h.is_symlink(), "Ссылки ZIP не поддерживаются");
                        // Some macOS writers omit the UTF-8 flag. zip already
                        // applies Unicode Path overrides to the raw name.
                        let name = match std::str::from_utf8(h.name_raw()) {
                            Ok(raw) => std::borrow::Cow::Borrowed(raw),
                            Err(_) => h.name()?,
                        };
                        // Some ZIP writers include the archive root itself.
                        if h.is_dir() && h.size() == 0 && name == "./" {
                            self.control.check()?;
                            continue;
                        }
                        Entry::new(&name, h.size(), h.is_dir())?
                    };
                    if !self.needed(&e) || e.dir {
                        self.visit(e, &mut io::empty())?
                    } else {
                        let mut data = if pwd.is_empty() {
                            a.by_index(i)
                        } else {
                            a.by_index_decrypt(i, pwd.as_bytes())
                        }
                        .context("Не удалось открыть ZIP. Проверьте пароль")?;
                        self.visit(e, &mut data)?;
                    }
                }
            }
            Format::Seven => {
                let mut a = sz::ArchiveReader::new_with_memory_limit(file, pwd.into(), 512 * 1024)
                    .context("Не удалось открыть 7z. Проверьте пароль")?;
                a.set_thread_count(Progress::threads().min(4) as u32);
                ensure!(
                    a.archive().files.len() <= MAX_ITEMS,
                    "Слишком много объектов"
                );
                let row = |h: &sz::ArchiveEntry| -> Result<Entry> {
                    ensure!(!h.is_anti_item(), "Удаляющие записи 7z не поддерживаются");
                    Entry::new(h.name(), h.size(), h.is_directory())
                };
                if matches!(self.op, Op::List) {
                    for h in &a.archive().files {
                        self.visit(row(h)?, &mut io::empty())?
                    }
                } else {
                    a.for_each_entries_with_decision(|h, r| {
                        let e = row(h).map_err(|e| sz::Error::Other(e.to_string().into()))?;
                        if self.count.saturating_add(e.size.unwrap_or(0)) > self.scan_limit {
                            return Err(sz::Error::Other("Превышен лимит чтения 7z".into()));
                        }
                        if !self.needed(&e) && !e.dir {
                            let size = e.size.unwrap_or(0);
                            let mut reader = Meter(&mut *r, self.progress);
                            if size > MAX_BYTES - self.count
                                || copy_checked(
                                    &mut reader,
                                    &mut io::sink(),
                                    size,
                                    &self.control,
                                    &mut self.buffer,
                                )
                                .map_err(|e| sz::Error::Other(e.to_string().into()))?
                                    != size
                            {
                                return Err(sz::Error::Other(
                                    "Некорректный размер потока 7z".into(),
                                ));
                            }
                        }
                        self.visit(e, r)
                            .map_err(|e| sz::Error::Other(e.to_string().into()))?;
                        Ok(if self.hit && matches!(self.op, Op::Preview(_)) {
                            sz::EntryDecision::Stop
                        } else {
                            sz::EntryDecision::Continue
                        })
                    })?;
                }
            }
            Format::Rar => self.rar(file, pwd)?,
            Format::Tar => self.tar(file).context("Ошибка чтения TAR")?,
            Format::Tgz => self
                .tar(MultiGzDecoder::new(file))
                .context("Ошибка чтения TAR.GZ")?,
            Format::Tzst => self
                .tar(zstd_reader(file)?)
                .context("Ошибка чтения TAR.ZST")?,
            Format::Gz | Format::Zst => {
                let name = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .context("Нет имени файла")?;
                let e = Entry {
                    name: safe(name)?,
                    dir: false,
                    size: None,
                };
                if format == Format::Gz {
                    self.visit(e, &mut MultiGzDecoder::new(file))?
                } else {
                    self.visit(e, &mut zstd_reader(file)?)?
                }
            }
            Format::Auto => unreachable!(),
        }
        ensure!(
            self.hit || !matches!(self.op, Op::Preview(_) | Op::Extract(_, Some(_))),
            "Файл не найден"
        );
        self.control.check()?;
        Ok(())
    }
}
fn zstd_reader(src: impl Read) -> io::Result<impl Read> {
    let mut decoder = zstd::Decoder::new(src)?;
    decoder.window_log_max(27)?; // 128 MiB
    Ok(decoder)
}

fn copy_checked(
    src: &mut dyn Read,
    out: &mut dyn Write,
    limit: u64,
    control: &Control,
    buf: &mut Vec<u8>,
) -> Result<u64> {
    // Reuse the buffer across entries. Larger reads increased peak memory
    // on 7z streams with a Delta filter without improving throughput.
    buf.resize(64 << 10, 0);
    let mut total = 0;
    loop {
        control.check()?;
        let room = limit - total;
        let cap = room.saturating_add(1).min(buf.len() as u64) as usize;
        let n = match src.read(&mut buf[..cap]) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            result => result?,
        };
        if n == 0 {
            return Ok(total);
        }
        ensure!(n as u64 <= room, "Размер файла превышает лимит");
        control.check()?;
        out.write_all(&buf[..n])?;
        total += n as u64;
    }
}
pub fn inspect(path: &Path, pwd: &str, p: &Progress) -> Result<Vec<Entry>> {
    let mut v = Visit::new(Op::List, p);
    let result = v.run(path, pwd);
    if result.is_err()
        && matches!(
            Format::detect(path),
            Ok(Format::Tar | Format::Tgz | Format::Tzst)
        )
        && v.control
            .check()
            .is_err_and(|e| e.kind() == io::ErrorKind::TimedOut)
    {
        result.context(TarListLimit)?;
    } else {
        result?;
    }
    Ok(v.rows)
}
/// Explicit retry for trusted, large TAR streams. Keep the ordinary full-read quotas.
pub fn inspect_large_tar(path: &Path, p: &Progress) -> Result<Vec<Entry>> {
    ensure!(
        matches!(
            Format::detect(path)?,
            Format::Tar | Format::Tgz | Format::Tzst
        ),
        "Требуется TAR"
    );
    let mut v = Visit::new(Op::List, p);
    v.scan_limit = MAX_BYTES + (1 << 30);
    v.control = Control::new(p, None);
    v.run(path, "")?;
    Ok(v.rows)
}
pub fn verify(path: &Path, pwd: &str, p: &Progress) -> Result<()> {
    Visit::new(Op::Check, p).run(path, pwd)
}
pub fn preview(path: &Path, pwd: &str, name: &str, p: &Progress) -> Result<Vec<u8>> {
    let mut v = Visit::new(Op::Preview(name), p);
    v.run(path, pwd)?;
    Ok(v.data)
}
pub fn extract(path: &Path, pwd: &str, dir: &Path, only: Option<&str>, p: &Progress) -> Result<()> {
    p.check()?;
    let guard = NewDir::create(dir)?;
    let result = Visit::new(Op::Extract(&guard, only), p).run(path, pwd);
    guard.finish(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FinalError;
    impl Read for FinalError {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "ошибка проверки потока",
            ))
        }
    }
    #[test]
    fn final_read_failure_removes_partial_files_including_empty_ones() -> Result<()> {
        let t = tempfile::tempdir()?;
        let p = Progress::default();
        for bytes in [b"".as_slice(), b"hello"] {
            let target = t.path().join("out");
            let guard = NewDir::create(&target)?;
            let mut visit = Visit::new(Op::Extract(&guard, None), &p);
            let entry = Entry::new("nested/data", bytes.len() as u64, false)?;
            let result = visit.visit(entry, &mut bytes.chain(FinalError));
            assert!(guard.finish(result).is_err());
            assert!(!target.try_exists()?);
        }
        Ok(())
    }
    #[test]
    fn cancellation_during_read_prevents_the_next_write() {
        struct Cancel(Progress);
        impl Read for Cancel {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.0.cancelled.store(true, Relaxed);
                buf[0] = 1;
                Ok(1)
            }
        }
        let p = Progress::default();
        let mut out = vec![];
        assert!(
            copy_checked(
                &mut Cancel(p.clone()),
                &mut out,
                1,
                &Control::new(&p, None),
                &mut Vec::new()
            )
            .is_err()
        );
        assert!(out.is_empty());
    }
    #[test]
    fn tar_scan_counts_skipped_entries_and_accepts_exact_limit() -> Result<()> {
        let mut builder = tar::Builder::new(Vec::new());
        for name in ["first", "last"] {
            let mut header = tar::Header::new_gnu();
            header.set_size(1);
            header.set_mode(0o644);
            builder.append_data(&mut header, name, b"x".as_slice())?;
        }
        let tar = builder.into_inner()?;
        let p = Progress::default();
        let mut short = Visit::new(Op::Preview("last"), &p);
        short.scan_limit = 1024;
        assert!(short.tar(&tar[..]).is_err());
        for delta in [-1, 0, 1] {
            let mut list = Visit::new(Op::List, &p);
            list.scan_limit = (tar.len() as i64 + delta) as u64;
            assert_eq!(list.tar(&tar[..]).is_ok(), delta >= 0);
        }
        let t = tempfile::tempdir()?;
        let path = t.path().join("fixture.tar");
        fs::write(&path, tar)?;
        assert_eq!(inspect_large_tar(&path, &p)?.len(), 2);
        Ok(())
    }
}
