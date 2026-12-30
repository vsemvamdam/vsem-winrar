//! Streaming archive operations. The UI never chooses a member's output path itself.
use anyhow::{Context, Result, bail, ensure};
use flate2::{Compression, read::MultiGzDecoder, write::GzEncoder};
use rayon::prelude::*;
use sevenz_rust2 as sz;
use std::{
    collections::HashSet,
    fs::{self, File},
    io::{self, BufReader, BufWriter, Read, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    },
};
use tempfile::{NamedTempFile, tempfile_in};
use walkdir::WalkDir;
use zip::{ZipArchive, ZipWriter, write::SimpleFileOptions};

mod limits;
mod unpack;
use limits::{DiskWriter, charge_names, space_check};
pub use unpack::{
    Entry, RollbackFailure, TarListLimit, extract, inspect, inspect_large_tar, preview, verify,
};
pub const MAX_ITEMS: usize = 200_000;
pub const MAX_BYTES: u64 = 512 << 30;
pub const MAX_PREVIEW: u64 = 8 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Auto,
    Zip,
    Seven,
    Tar,
    Tgz,
    Tzst,
    Gz,
    Zst,
    Rar,
}
impl Format {
    pub const CREATE: [Self; 8] = [
        Self::Auto,
        Self::Zip,
        Self::Seven,
        Self::Tzst,
        Self::Tgz,
        Self::Tar,
        Self::Gz,
        Self::Zst,
    ];
    pub fn suffix(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Zip => "zip",
            Self::Seven => "7z",
            Self::Tar => "tar",
            Self::Tgz => "tar.gz",
            Self::Tzst => "tar.zst",
            Self::Rar => "rar",
            Self::Gz => "gz",
            Self::Zst => "zst",
        }
    }
    pub fn detect(p: &Path) -> Result<Self> {
        let name = p
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_lowercase();
        for (s, f) in [
            (".tar.gz", Self::Tgz),
            (".tgz", Self::Tgz),
            (".tar.zst", Self::Tzst),
            (".tar.zstd", Self::Tzst),
            (".tzst", Self::Tzst),
            (".zip", Self::Zip),
            (".7z", Self::Seven),
            (".tar", Self::Tar),
            (".rar", Self::Rar),
            (".gz", Self::Gz),
            (".zst", Self::Zst),
            (".zstd", Self::Zst),
        ] {
            if name.ends_with(s) {
                return Ok(f);
            }
        }
        bail!("Неподдерживаемый формат архива")
    }
    pub fn encrypted(self) -> bool {
        matches!(self, Self::Auto | Self::Zip | Self::Seven)
    }
    pub fn resolve(self, paths: &[PathBuf], password: bool) -> Self {
        if self != Self::Auto {
            return self;
        }
        if password {
            return Self::Seven;
        }
        if paths
            .iter()
            .any(|p| fs::metadata(p).is_ok_and(|m| prefers_tar_zst(p, &m)))
        {
            Self::Tzst
        } else {
            Self::Zip
        }
    }
}
pub fn prefers_tar_zst(path: &Path, meta: &fs::Metadata) -> bool {
    meta.is_dir() || (meta.len() >= 32 << 20 && !compressed(path))
}
pub fn compressed(p: &Path) -> bool {
    matches!(
        p.extension()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_lowercase()
            .as_str(),
        "jpg"
            | "jpeg"
            | "png"
            | "webp"
            | "heic"
            | "avif"
            | "mp4"
            | "m4v"
            | "mp3"
            | "flac"
            | "aac"
            | "mkv"
            | "mov"
            | "webm"
            | "ogg"
            | "zip"
            | "7z"
            | "gz"
            | "zst"
            | "zstd"
            | "rar"
            | "xz"
            | "bz2"
            | "docx"
            | "pptx"
            | "xlsx"
    )
}
#[derive(Clone, Default)]
pub struct Progress {
    pub done: Arc<AtomicU64>,
    pub total: Arc<AtomicU64>,
    pub cancelled: Arc<AtomicBool>,
}
impl Progress {
    pub fn check(&self) -> io::Result<()> {
        if self.cancelled.load(Relaxed) {
            return Err(io::Error::other("Операция отменена"));
        }
        Ok(())
    }
    pub fn threads() -> usize {
        std::thread::available_parallelism()
            .map_or(1, usize::from)
            .min(8)
    }
}
struct Meter<'a, R>(R, &'a Progress);
impl<R: Read> Read for Meter<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.1.check()?;
        let n = self.0.read(buf)?;
        self.1.done.fetch_add(n as u64, Relaxed);
        Ok(n)
    }
}

fn safe(raw: &str) -> Result<String> {
    ensure!(raw.len() <= 4096, "Слишком длинный путь");
    let path = raw.replace('\\', "/");
    let path = path.trim_end_matches('/');
    let path = path.trim_start_matches("./");
    ensure!(
        !path.is_empty() && path.split('/').count() <= 128,
        "Некорректный путь"
    );
    for part in path.split('/') {
        ensure!(
            !part.is_empty()
                && !part.ends_with(['.', ' '])
                && !part.contains([':', '<', '>', '"', '|', '?', '*'])
                && !part.chars().any(|c| c.is_control()
                    || matches!(c,'\u{202a}'..='\u{202e}'|'\u{2066}'..='\u{2069}')),
            "Небезопасный путь: {raw:?}"
        );
        let stem = part.split('.').next().unwrap().trim_end().to_uppercase();
        ensure!(
            !matches!(
                stem.as_str(),
                "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
            ) && !((stem.starts_with("COM") || stem.starts_with("LPT"))
                && stem.chars().count() == 4
                && stem.ends_with([
                    '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', '¹', '²', '³'
                ])),
            "Зарезервированное имя: {part}"
        );
    }
    Ok(path.to_owned())
}
struct Source {
    path: PathBuf,
    name: String,
    size: u64,
    dir: bool,
}
impl Source {
    fn text(&self) -> bool {
        let ext = self
            .path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or_default();
        matches!(
            ext.to_ascii_lowercase().as_str(),
            "txt" | "csv" | "tsv" | "json" | "jsonl" | "xml" | "log" | "html" | "sql" | "md"
        )
    }
    fn wav(&self) -> bool {
        self.path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("wav"))
    }

    fn open_file(&self) -> Result<File> {
        ensure!(
            self.path.symlink_metadata()?.is_file(),
            "Источник изменился"
        );
        let file = File::open(&self.path).with_context(|| self.name.clone())?;
        ensure!(
            file.metadata()?.len() == self.size,
            "Размер файла изменился"
        );
        Ok(file)
    }
    fn open<'a>(&self, p: &'a Progress) -> Result<Meter<'a, BufReader<File>>> {
        Ok(Meter(
            BufReader::with_capacity(128 << 10, self.open_file()?),
            p,
        ))
    }
}
fn sources(paths: &[PathBuf], p: &Progress) -> Result<Vec<Source>> {
    let mut list = Vec::new();
    let mut unique = HashSet::new();
    let mut total = 0u64;
    let mut name_bytes = limits::NAME_BYTES;
    for root in paths {
        ensure!(
            !root.symlink_metadata()?.is_symlink(),
            "Ссылки не поддерживаются"
        );
        let root = root.canonicalize()?;
        let base = root
            .parent()
            .context("Укажите файл или папку вместо корня диска")?;
        for entry in WalkDir::new(&root).follow_links(false).sort_by_file_name() {
            p.check()?;
            let entry = entry?;
            ensure!(
                entry.file_type().is_file() || entry.file_type().is_dir(),
                "Ссылка или специальный файл: {}",
                entry.path().display()
            );
            let rel = entry
                .path()
                .strip_prefix(base)?
                .to_str()
                .context("Для имён нужен UTF-8")?;
            #[cfg(unix)]
            ensure!(!rel.contains('\\'), "Обратная косая черта в имени файла");
            let name = safe(rel)?;
            charge_names(&mut name_bytes, &name)?;
            ensure!(
                unique.insert(name.to_lowercase()),
                "Повтор имени в архиве: {name}"
            );
            let dir = entry.file_type().is_dir();
            let size = if dir { 0 } else { entry.metadata()?.len() };
            total = total.checked_add(size).context("Слишком большой объём")?;
            ensure!(
                list.len() < MAX_ITEMS && total <= MAX_BYTES,
                "Превышен лимит архива"
            );
            list.push(Source {
                path: entry.into_path(),
                name,
                size,
                dir,
            });
        }
    }
    ensure!(!list.is_empty(), "Добавьте файлы");
    p.total.store(total, Relaxed);
    Ok(list)
}

const ZIP_BATCH_BYTES: u64 = 256 << 20;

// Keep the spill budget per batch, not per archive. Balanced subdivisions
// avoid a serial tail for e.g. seven 37 MiB files plus their directory.
fn zip_batches(mut rest: &[Source], workers: usize) -> impl Iterator<Item = &[Source]> {
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let mut n = workers.min(rest.len());
        while n > 1 && rest[..n].iter().map(|s| s.size).sum::<u64>() > ZIP_BATCH_BYTES {
            n = n.div_ceil(2);
        }
        let (batch, next) = rest.split_at(n);
        rest = next;
        Some(batch)
    })
}

// The full input is still read and counted once after probing.
fn bin_resists_deflate(s: &Source, p: &Progress) -> Result<bool> {
    use std::io::{Seek, SeekFrom};
    if s.size < 256 << 10
        || !s
            .path
            .extension()
            .is_some_and(|x| x.eq_ignore_ascii_case("bin"))
    {
        return Ok(false);
    }
    let mut file = s.open_file()?;
    // The first sample must cover more than a full Deflate history window.
    // Short isolated samples miss repeated blocks 16–32 KiB apart.
    let mut buf = [0; 64 << 10];
    let end = s.size - (16 << 10);
    for (offset, len) in [(0, 64 << 10), (end / 2, 16 << 10), (end, 16 << 10)] {
        p.check()?;
        file.seek(SeekFrom::Start(offset))?;
        let sample = &mut buf[..len];
        file.read_exact(sample)?;
        let mut enc = flate2::write::DeflateEncoder::new(io::sink(), Compression::new(5));
        enc.write_all(sample)?;
        enc.try_finish()?;
        if enc.total_out() < sample.len() as u64 {
            return Ok(false);
        }
    }
    Ok(true)
}

fn deflate_level(s: &Source, level: u32) -> u32 {
    if level < 5 || s.size < 64 << 10 {
        return level;
    }
    if s.text() {
        level.max(7)
    } else if s.wav() {
        9
    } else {
        level
    }
}

fn add_zip<W: Write + io::Seek>(
    w: &mut ZipWriter<&mut W>,
    s: &Source,
    stored: bool,
    level: u32,
    pwd: &str,
    p: &Progress,
) -> Result<()> {
    let mut o = SimpleFileOptions::default().large_file(s.size >= 0xffff_ffff);
    if s.dir {
        w.add_directory(&s.name, o)?;
        return Ok(());
    }
    if stored {
        o = o.compression_method(zip::CompressionMethod::Stored)
    } else {
        o = o
            .compression_method(zip::CompressionMethod::Deflated)
            .compression_level(Some(deflate_level(s, level).into()))
    }
    if !pwd.is_empty() {
        o = o.with_aes_encryption(zip::AesMode::Aes256, pwd)
    }
    w.start_file(&s.name, o)?;
    ensure!(
        io::copy(&mut s.open(p)?, w)? == s.size,
        "Файл изменился во время чтения"
    );
    Ok(())
}
fn pack_zip(
    out: &mut DiskWriter<&mut File>,
    parent: &Path,
    list: &[Source],
    level: u32,
    pwd: &str,
    p: &Progress,
) -> Result<()> {
    let mut w = ZipWriter::new(out);
    // Parallel deflate is bounded by the number of workers, even for long lists.
    let n = Progress::threads().min(list.len());
    let pool = rayon::ThreadPoolBuilder::new().num_threads(n).build()?;
    let mut members = Vec::with_capacity(n);
    for batch in zip_batches(list, n) {
        p.check()?;
        members.clear();
        for s in batch {
            let stored =
                compressed(&s.path) || (pwd.is_empty() && level <= 5 && bin_resists_deflate(s, p)?);
            members.push((s, stored));
        }
        let bytes: u64 = batch.iter().map(|s| s.size).sum();
        if pwd.is_empty()
            && bytes <= ZIP_BATCH_BYTES
            && members
                .iter()
                .filter(|(s, stored)| s.size > 65536 && !stored)
                .count()
                > 1
            && space_check(fs4::available_space(parent)?, 2 * bytes + (16 << 20)).is_ok()
        {
            let parts = pool.install(|| {
                members
                    .par_iter()
                    .map(|&(s, stored)| -> Result<File> {
                        let mut part = tempfile_in(parent)?;
                        let mut checked = DiskWriter::new(&mut part, parent, p);
                        let mut z = ZipWriter::new(&mut checked);
                        add_zip(&mut z, s, stored, level, "", p)?;
                        z.finish()?;
                        Ok(part)
                    })
                    .collect::<Result<Vec<_>>>()
            })?;
            for part in parts {
                p.check()?;
                let mut a = ZipArchive::new(part)?;
                w.raw_copy_file(a.by_index(0)?)?;
            }
        } else {
            for &(s, stored) in &members {
                add_zip(&mut w, s, stored, level, pwd, p)?
            }
        }
    }
    w.finish()?;
    Ok(())
}
fn lzma2_options(
    source: &Source,
    size: u64,
    level: u32,
    p: &Progress,
) -> Result<sz::encoder_options::Lzma2Options> {
    use sz::encoder_options::Lzma2Options;
    // A failed Deflate probe does not exclude longer-range matches.
    let fast_bin = level <= 5 && bin_resists_deflate(source, p)?;
    let preset = if fast_bin { 1 } else { level.min(7) };
    let threads = if size > 16 << 20 {
        Progress::threads().min(4)
    } else {
        1
    };
    let mut options = if threads == 1 {
        Lzma2Options::from_level(preset)
    } else {
        let chunk = if fast_bin { 2 << 20 } else { 4 << 20 };
        Lzma2Options::from_level_mt(preset, threads as u32, chunk)
    };
    // A block cannot refer back farther than its own length. Keep the
    // preset dictionary for large high-compression inputs.
    let max_dict = match preset {
        1 => 1 << 20,
        2 => 2 << 20,
        3..=5 if size > 2 << 20 && (source.text() || source.wav()) => 2 << 20,
        3 | 4 => 4 << 20,
        5 | 6 => 8 << 20,
        _ => 16 << 20,
    };
    options.set_dictionary_size(size.clamp(4096, max_dict).next_power_of_two() as u32);
    options.set_cancellation(p.cancelled.clone());
    Ok(options)
}

fn pack_7z(
    out: &mut DiskWriter<&mut File>,
    list: &[Source],
    level: u32,
    pwd: &str,
    p: &Progress,
) -> Result<()> {
    use sz::encoder_options::AesEncoderOptions;
    let mut w = sz::ArchiveWriter::new(out)?;
    w.set_encrypt_header(!pwd.is_empty());
    let mut rest = list;
    while let Some(s) = rest.first() {
        p.check()?;
        // Share LZMA2 history for consecutive small files. Bound both
        // retained input (2 MiB) and the cost of reading a single member.
        let count = rest
            .iter()
            .take(32)
            .take_while(|s| !s.dir && (1..=65536).contains(&s.size) && !compressed(&s.path))
            .count()
            .max(1);
        let (group, next) = rest.split_at(count);
        rest = next;
        let mut methods = Vec::new();
        if !pwd.is_empty() {
            methods.push(AesEncoderOptions::new(sz::Password::new(pwd)).into())
        }
        if level <= 5 && compressed(&s.path) {
            methods.push(sz::EncoderMethod::COPY.into());
        } else {
            let size = group.iter().map(|s| s.size).sum();
            methods.push(lzma2_options(s, size, level, p)?.into());
        }
        w.set_content_methods(methods);
        if count > 1 {
            let mut entries = Vec::with_capacity(count);
            let mut readers = Vec::with_capacity(count);
            for source in group {
                p.check()?;
                let mut data = Vec::with_capacity(source.size as usize + 1);
                source
                    .open(p)?
                    .take(source.size + 1)
                    .read_to_end(&mut data)?;
                ensure!(
                    data.len() as u64 == source.size,
                    "Размер источника изменился"
                );
                entries.push(sz::ArchiveEntry::from_path(
                    &source.path,
                    source.name.clone(),
                ));
                readers.push(sz::SourceReader::new(io::Cursor::new(data)));
            }
            w.push_archive_entries(entries, readers)?;
            continue;
        }
        let entry = sz::ArchiveEntry::from_path(&s.path, s.name.clone());
        let src = if s.dir { None } else { Some(s.open(p)?) };
        let added = w.push_archive_entry(entry, src)?;
        ensure!(added.size() == s.size, "Размер источника изменился");
    }
    w.finish()?;
    Ok(())
}
fn pack_tar<W: Write>(out: W, list: &[Source], p: &Progress) -> Result<W> {
    let mut tar = tar::Builder::new(out);
    for s in list {
        p.check()?;
        let mut h = tar::Header::new_gnu();
        h.set_size(s.size);
        h.set_mode(if s.dir { 0o755 } else { 0o644 });
        h.set_entry_type(if s.dir {
            tar::EntryType::Directory
        } else {
            tar::EntryType::Regular
        });
        if let Ok(when) = s
            .path
            .metadata()?
            .modified()?
            .duration_since(std::time::UNIX_EPOCH)
        {
            h.set_mtime(when.as_secs())
        }
        if s.dir {
            tar.append_data(&mut h, &s.name, io::empty())?
        } else {
            let start = p.done.load(Relaxed);
            tar.append_data(&mut h, &s.name, s.open(p)?)?;
            ensure!(
                p.done.load(Relaxed) - start == s.size,
                "Размер источника изменился"
            )
        }
    }
    Ok(tar.into_inner()?)
}
/// No overwrite. Final name appears only after a successful encoder finish.
pub fn create(
    paths: &[PathBuf],
    dest: &Path,
    format: Format,
    level: u32,
    pwd: &str,
    p: &Progress,
) -> Result<()> {
    ensure!((1..=9).contains(&level), "Уровень должен быть от 1 до 9");
    let f = format.resolve(paths, !pwd.is_empty());
    ensure!(
        Format::detect(dest)? == f,
        "Неверное расширение, нужно .{}",
        f.suffix()
    );
    ensure!(
        pwd.is_empty() || f.encrypted(),
        "Шифрование поддерживается в ZIP и 7z"
    );
    ensure!(!dest.try_exists()?, "Архив с таким именем уже есть");
    let list = sources(paths, p)?;
    let parent = dest
        .parent()
        .filter(|d| !d.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    space_check(
        fs4::available_space(parent)?,
        if f == Format::Tar {
            p.total.load(Relaxed)
        } else {
            0
        },
    )?;
    let mut tmp = NamedTempFile::new_in(parent)?;
    let out = &mut DiskWriter::new(tmp.as_file_mut(), parent, p);
    let single = |out: &mut dyn Write| -> Result<()> {
        ensure!(
            list.len() == 1 && !list[0].dir,
            "Для нескольких файлов выберите TAR.GZ или TAR.ZST"
        );
        ensure!(
            io::copy(&mut list[0].open(p)?, out)? == list[0].size,
            "Файл изменился"
        );
        Ok(())
    };
    match f {
        Format::Zip => pack_zip(out, parent, &list, level, pwd, p)?,
        Format::Seven => pack_7z(out, &list, level, pwd, p)?,
        Format::Tar => {
            pack_tar(out, &list, p)?;
        }
        Format::Gz | Format::Tgz => {
            let mut enc = GzEncoder::new(out, Compression::new(level));
            if f == Format::Gz {
                single(&mut enc)?
            } else {
                pack_tar(&mut enc, &list, p)?;
            }
            enc.finish()?;
        }
        Format::Zst | Format::Tzst => {
            let mut enc = zstd::Encoder::new(out, level as i32)?;
            enc.multithread(Progress::threads() as u32)?;
            enc.include_checksum(true)?;
            if f == Format::Zst {
                single(&mut enc)?
            } else {
                pack_tar(&mut enc, &list, p)?;
            }
            enc.finish()?;
        }
        _ => bail!("Создание RAR не поддерживается"),
    }
    p.check()?;
    tmp.as_file().sync_all()?;
    p.check()?;
    tmp.persist_noclobber(dest)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zip_tuning_respects_fast_levels_and_small_inputs() {
        let level = |name: &str, size: u64, requested| {
            deflate_level(
                &Source {
                    path: name.into(),
                    name: name.to_owned(),
                    size,
                    dir: false,
                },
                requested,
            )
        };
        assert_eq!(level("data.JsOnL", 65536, 5), 7);
        assert_eq!(level("data.csv", 65536, 8), 8);
        assert_eq!(level("track.WAV", 65536, 5), 9);
        assert_eq!(level("track.wav", 65535, 5), 5);
        assert_eq!(level("data.txt", 65536, 4), 4);
        assert_eq!(level("data.bin", 65536, 5), 5);
    }

    #[test]
    fn zip_spill_budget_is_per_batch() {
        let groups = |sizes: &[u64], workers| {
            let items: Vec<_> = sizes
                .iter()
                .map(|&mb| Source {
                    path: PathBuf::new(),
                    name: String::new(),
                    size: mb << 20,
                    dir: mb == 0,
                })
                .collect();
            zip_batches(&items, workers)
                .map(|batch| {
                    assert!(batch.len() <= workers);
                    assert!(
                        batch.len() == 1
                            || batch.iter().map(|s| s.size).sum::<u64>() <= ZIP_BATCH_BYTES
                    );
                    batch.len()
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(groups(&[0, 36, 36, 36, 36, 36, 36, 36], 8), [8]);
        assert_eq!(groups(&[128, 128], 8), [2]);
        assert_eq!(groups(&[0, 37, 37, 37, 37, 37, 37, 37], 8), [4, 4]);
        assert_eq!(groups(&[500, 1, 2], 8), [1, 2]);
        assert_eq!(groups(&[1, 2], 1), [1, 1]);
    }
}
