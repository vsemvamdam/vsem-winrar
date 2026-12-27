use super::*;
use rars::ExtractionDecision;
use std::{cell::RefCell, rc::Rc};

// The callback API accepts the same cancellation token as the parser and
// walks solid archives once. open_member instead owns a private token.
struct Sink {
    out: Box<dyn Write>,
    left: u64,
    control: Control,
    done: Arc<AtomicU64>,
}
impl Write for Sink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.control.check()?;
        if buf.len() as u64 > self.left {
            return Err(io::Error::other("Размер файла RAR превышает заявленный"));
        }
        let n = self.out.write(buf)?;
        self.left -= n as u64;
        self.done.fetch_add(n as u64, Relaxed);
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }
}

#[derive(Default, Clone)]
struct Buffer(Rc<RefCell<Vec<u8>>>);
impl Write for Buffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.borrow_mut().write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn entry(m: &rars::ArchiveMemberMeta) -> Result<Entry> {
    ensure!(
        !m.is_redirection && !m.is_split_before && !m.is_split_after,
        "Ссылка или многотомный RAR"
    );
    Entry::new(
        std::str::from_utf8(&m.name)?,
        m.unpacked_size,
        m.is_directory,
    )
}

impl Visit<'_> {
    pub(super) fn rar(
        &mut self,
        file: impl Read + io::Seek + Send + 'static,
        pwd: &str,
    ) -> Result<()> {
        let token = rars::ReadCancellation::from(self.progress.cancelled.clone());
        let mut opt = rars::ArchiveReadOptions::default().with_cancellation(&token);
        opt.password = (!pwd.is_empty()).then_some(pwd.as_bytes());
        opt.max_header_count = Some(MAX_ITEMS as u64 + 64);
        opt.max_header_bytes = Some(256 << 20);
        opt.rar50_dictionary_size_limit = Some(512 << 20);
        opt.max_reader_workspace_bytes = Some(768 << 20);
        opt.max_total_output_bytes = Some(self.scan_limit.min(MAX_BYTES));
        opt.solid_skip_budget = Some(self.scan_limit.min(MAX_BYTES));
        let archive = rars::ArchiveReader::read_reader_with_options(file, opt)
            .context("Не удалось открыть RAR. Проверьте архив и пароль")?;
        let mut expected = 0;
        for member in archive.members() {
            let e = entry(&member.meta)?;
            self.admit(&e)?;
            if matches!(self.op, Op::List) {
                self.rows.push(e);
            } else if self.needed(&e) {
                if matches!(self.op, Op::Preview(_)) {
                    ensure!(
                        !e.dir && member.meta.unpacked_size <= MAX_PREVIEW,
                        "Превышен лимит предпросмотра"
                    );
                }
                expected += member.meta.unpacked_size;
            }
        }
        if matches!(self.op, Op::List) {
            return Ok(());
        }
        let buffer = Buffer::default();
        let start = self.progress.done.load(Relaxed);
        archive.extract_with_control(opt, |member| {
            self.rar_destination(member, &buffer)
                .map_err(|e| rars::Error::from(io::Error::other(e)))
        })?;
        ensure!(
            self.progress.done.load(Relaxed).checked_sub(start) == Some(expected),
            "Размер данных RAR не совпадает с заголовками"
        );
        self.data = buffer.0.take();
        Ok(())
    }

    fn rar_destination(
        &mut self,
        member: &rars::ArchiveMember,
        buffer: &Buffer,
    ) -> Result<ExtractionDecision> {
        self.control.check()?;
        if self.hit && matches!(self.op, Op::Preview(_) | Op::Extract(_, Some(_))) {
            return Ok(ExtractionDecision::Stop);
        }
        let e = entry(&member.meta)?;
        if !self.needed(&e) {
            return Ok(ExtractionDecision::Skip);
        }
        self.hit = true;
        if e.dir {
            if let Op::Extract(dir, _) = self.op {
                dir.directory(&e.name)?;
            }
            return Ok(ExtractionDecision::Skip);
        }
        let out: Box<dyn Write> = match self.op {
            Op::Preview(_) => Box::new(buffer.clone()),
            Op::Extract(dir, _) => Box::new(dir.file(&e, self.progress)?),
            Op::Check => Box::new(io::sink()),
            Op::List => unreachable!(),
        };
        Ok(ExtractionDecision::Extract(Box::new(Sink {
            out,
            left: member.meta.unpacked_size,
            control: self.control.clone(),
            done: self.progress.done.clone(),
        })))
    }
}
