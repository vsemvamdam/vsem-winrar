use super::*;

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
    Extract(&'a Path, Option<&'a str>),
    Preview(&'a str),
}
struct Visit<'a> {
    op: Op<'a>,
    rows: Vec<Entry>,
    names: HashSet<String>,
    data: Vec<u8>,
    hit: bool,
    count: u64,
    progress: &'a Progress,
}
impl<'a> Visit<'a> {
    fn new(op: Op<'a>, progress: &'a Progress) -> Self {
        Self {
            op,
            rows: Vec::new(),
            names: HashSet::new(),
            data: vec![],
            hit: false,
            count: 0,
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
    fn visit_stream(&mut self, entry: Entry, src: &mut dyn Read) -> Result<()> {
        self.progress.check()?;
        ensure!(self.rows.len() < MAX_ITEMS, "Слишком много объектов");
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
        if self.needed(&entry) {
            self.hit = true;
            let mut copy = |out: &mut dyn Write, cap: u64| -> Result<()> {
                ensure!(
                    entry.size.unwrap_or(0) <= cap,
                    "Размер файла превышает лимит"
                );
                // Read one extra byte to check EOF and the codec's integrity trailer.
                let mut limited = (&mut *src).take(entry.size.unwrap_or(cap) + 1);
                let len = io::copy(&mut limited, out)?;
                ensure!(len <= cap, "Размер файла превышает лимит");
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
                    let dest = dir.join(&entry.name);
                    if entry.dir {
                        fs::create_dir_all(dest)?
                    } else {
                        fs::create_dir_all(dest.parent().context("Нет папки")?)?;
                        let mut out = BufWriter::with_capacity(128 << 10, File::create_new(dest)?);
                        copy(&mut out, limit)?;
                        out.flush()?;
                    }
                }
                Op::Check if !entry.dir => copy(&mut io::sink(), limit)?,
                _ => {}
            }
        }
        self.rows.push(entry);
        Ok(())
    }
    fn tar(&mut self, stream: impl Read) -> Result<()> {
        // Count discarded members and metadata too when walking compressed TARs.
        let mut a = tar::Archive::new(Meter(stream, self.progress).take(MAX_BYTES + (1 << 30)));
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
                continue;
            }
            let e = Entry::new(name, item.size(), ty.is_dir())?;
            // The outer meter already includes the contents and padding.
            self.visit_stream(e, &mut item)?;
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
        ensure!(stream.limit() > 0, "Превышен лимит TAR");
        Ok(())
    }
    fn run(&mut self, path: &Path, pwd: &str) -> Result<()> {
        self.progress.check()?;
        let file = BufReader::with_capacity(
            128 << 10,
            File::open(path).context("Не удалось открыть файл архива")?,
        );
        ensure!(file.get_ref().metadata()?.len() > 0, "Файл архива пуст");
        let format = Format::detect(path)?;
        match format {
            Format::Zip => {
                let mut a = ZipArchive::new(file).context("Не удалось прочитать ZIP")?;
                ensure!(a.len() <= MAX_ITEMS, "Слишком много файлов");
                for i in 0..a.len() {
                    let e = {
                        let h = a.by_index_raw(i)?;
                        ensure!(!h.is_symlink(), "Ссылки ZIP не поддерживаются");
                        // Some macOS writers omit the UTF-8 flag. zip already
                        // applies Unicode Path overrides to the raw name.
                        let name = std::str::from_utf8(h.name_raw()).unwrap_or_else(|_| h.name());
                        Entry::new(name, h.size(), h.is_dir())?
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
                    a.for_each_entries(|h, r| {
                        let e = row(h).map_err(|e| sz::Error::Other(e.to_string().into()))?;
                        if !self.needed(&e) && !e.dir {
                            ensure_read(
                                r,
                                e.size.unwrap_or(0),
                                MAX_BYTES - self.count,
                                self.progress,
                            )?;
                        }
                        self.visit(e, r)
                            .map_err(|e| sz::Error::Other(e.to_string().into()))?;
                        Ok(!(self.hit && matches!(self.op, Op::Preview(_))))
                    })?;
                }
            }
            Format::Rar => {
                let mut opt = rars::ArchiveReadOptions::default();
                opt.password = (!pwd.is_empty()).then_some(pwd.as_bytes());
                opt.max_header_count = Some(MAX_ITEMS as u64 + 64);
                opt.max_header_bytes = Some(256 << 20);
                opt.rar50_dictionary_size_limit = Some(512 << 20);
                let a = rars::ArchiveReader::read_reader_with_options(file, opt)
                    .context("Не удалось открыть RAR. Проверьте архив и пароль")?;
                for (i, h) in a.members().enumerate() {
                    let m = h.meta;
                    ensure!(
                        !m.is_redirection && !m.is_split_before && !m.is_split_after,
                        "Ссылка или многотомный RAR"
                    );
                    let e = Entry::new(
                        std::str::from_utf8(&m.name)?,
                        m.unpacked_size,
                        m.is_directory,
                    )?;
                    if !self.needed(&e) || e.dir {
                        self.visit(e, &mut io::empty())?
                    } else {
                        self.visit(e, &mut a.open_member(i, opt)?)?
                    }
                }
            }
            Format::Tar => self.tar(file).context("Ошибка чтения TAR")?,
            Format::Tgz => self
                .tar(MultiGzDecoder::new(file))
                .context("Ошибка чтения TAR.GZ")?,
            Format::Tzst => self
                .tar(zstd::Decoder::new(file)?)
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
                    self.visit(e, &mut zstd::Decoder::new(file)?)?
                }
            }
            Format::Auto => unreachable!(),
        }
        ensure!(
            self.hit || !matches!(self.op, Op::Preview(_) | Op::Extract(_, Some(_))),
            "Файл не найден"
        );
        self.progress.check()?;
        Ok(())
    }
}
fn ensure_read(src: &mut dyn Read, n: u64, limit: u64, p: &Progress) -> io::Result<()> {
    if n > limit || io::copy(&mut Meter(src, p).take(n + 1), &mut io::sink())? != n {
        return Err(io::Error::other("Некорректный размер потока 7z"));
    }
    Ok(())
}
pub fn inspect(path: &Path, pwd: &str, p: &Progress) -> Result<Vec<Entry>> {
    let mut v = Visit::new(Op::List, p);
    v.run(path, pwd)?;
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
/// Only a freshly-created directory can be owned by this guard.
struct NewDir<'a>(&'a Path);
impl Drop for NewDir<'_> {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.0);
    }
}
pub fn extract(path: &Path, pwd: &str, dir: &Path, only: Option<&str>, p: &Progress) -> Result<()> {
    p.check()?;
    let builder = fs::DirBuilder::new();
    #[cfg(unix)]
    let builder = {
        use std::os::unix::fs::DirBuilderExt;
        let mut b = builder;
        b.mode(0o700);
        b
    };
    builder
        .create(dir)
        .context("Нужна новая папка. Проверьте имя и права доступа")?;
    let guard = NewDir(dir);
    Visit::new(Op::Extract(dir, only), p).run(path, pwd)?;
    std::mem::forget(guard);
    Ok(())
}
