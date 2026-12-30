use anyhow::Result;
use std::{fs, io::Write, path::Path, sync::atomic::Ordering};
use tempfile::tempdir;
use vsem_winrar::*;

fn progress() -> Progress {
    Progress::default()
}
fn roundtrip(f: Format, pass: &str) -> Result<()> {
    let dir = tempdir()?;
    let root = dir.path();
    let src = root.join("Проект");
    fs::create_dir_all(src.join("Empty"))?;
    fs::write(src.join("пример.txt"), "Hello VSEM!")?;
    fs::write(src.join("zero"), "")?;
    fs::write(src.join("é.bin"), vec![41; 209715])?;
    let out = root.join(format!("pack.{}", f.suffix()));
    create(&[src], &out, f, 3, pass, &progress())?;
    let rows = inspect(&out, pass, &progress())?;
    assert_eq!(rows.len(), 5, "{rows:?}");
    verify(&out, pass, &progress())?;
    let name = "Проект/пример.txt";
    assert_eq!(preview(&out, pass, name, &progress())?, b"Hello VSEM!");
    let all = root.join("all");
    if !pass.is_empty() {
        assert!(extract(&out, "wrong", &all, None, &progress()).is_err());
        assert!(!all.exists());
    }
    extract(&out, pass, &all, None, &progress())?;
    assert!(all.join("Проект/Empty").is_dir());
    assert_eq!(fs::read(all.join("Проект/zero"))?, b"");
    assert_eq!(fs::read(all.join("Проект/é.bin"))?, vec![41; 209715]);
    let some = root.join("one");
    extract(&out, pass, &some, Some(name), &progress())?;
    assert_eq!(fs::read(some.join(name))?, b"Hello VSEM!");
    assert!(!some.join("Проект/é.bin").exists());
    Ok(())
}
#[test]
fn zip_normal() -> Result<()> {
    roundtrip(Format::Zip, "")
}
#[test]
fn zip_aes() -> Result<()> {
    roundtrip(Format::Zip, "пароль #123")
}
#[test]
fn seven_normal() -> Result<()> {
    roundtrip(Format::Seven, "")
}
#[test]
fn seven_preview_stops_before_the_next_block() -> Result<()> {
    let t = tempdir()?;
    let first = t.path().join("first");
    let tail = t.path().join("tail");
    fs::write(&first, b"chosen")?;
    fs::write(&tail, vec![23; 128 << 10])?;
    let archive = t.path().join("two.7z");
    create(&[first, tail], &archive, Format::Seven, 3, "", &progress())?;
    let p = progress();
    assert_eq!(preview(&archive, "", "first", &p)?, b"chosen");
    assert_eq!(p.done.load(Ordering::Relaxed), 6);
    let full = progress();
    verify(&archive, "", &full)?;
    assert_eq!(full.done.load(Ordering::Relaxed), 6 + (128 << 10));
    Ok(())
}
#[test]
fn tar_root_marker_cannot_hide_payload() -> Result<()> {
    let t = tempdir()?;
    for bytes in [b"".as_slice(), b"invalid"] {
        let archive = t.path().join("root.tar");
        let mut a = tar::Builder::new(fs::File::create(&archive)?);
        let mut h = tar::Header::new_gnu();
        h.set_path(".")?;
        h.set_entry_type(tar::EntryType::Directory);
        h.set_size(bytes.len() as u64);
        h.set_cksum();
        a.append(&h, bytes)?;
        a.finish()?;
        drop(a);
        assert_eq!(verify(&archive, "", &progress()).is_ok(), bytes.is_empty());
    }
    Ok(())
}
#[test]
fn seven_aes() -> Result<()> {
    roundtrip(Format::Seven, "пароль #123")
}

#[test]
fn solid_groups_keep_order_progress_and_individual_files() -> Result<()> {
    let t = tempdir()?;
    let mut inputs = Vec::new();
    for i in 0..70 {
        let path = t.path().join(format!("part-{i:02}.txt"));
        fs::write(&path, format!("строка {i}\n").repeat(100))?;
        inputs.push(path);
    }
    for (name, size) in [("zero", 0), ("image.PNG", 75000), ("large", 131073)] {
        let path = t.path().join(name);
        fs::write(&path, vec![31; size])?;
        inputs.push(path);
    }
    let archive = t.path().join("parts.7z");
    let p = progress();
    create(&inputs, &archive, Format::Seven, 5, "", &p)?;
    let size = inputs
        .iter()
        .map(|path| fs::metadata(path).unwrap().len())
        .sum::<u64>();
    assert_eq!(p.done.load(Ordering::Relaxed), size);
    let rows = inspect(&archive, "", &progress())?;
    assert_eq!(rows.len(), inputs.len());
    for (row, path) in rows.iter().zip(&inputs) {
        assert_eq!(Path::new(&row.name), Path::new(path.file_name().unwrap()));
    }
    let first = progress();
    assert_eq!(
        preview(&archive, "", "part-00.txt", &first)?,
        fs::read(&inputs[0])?
    );
    assert_eq!(
        first.done.load(Ordering::Relaxed),
        fs::metadata(&inputs[0])?.len()
    );
    assert_eq!(
        preview(&archive, "", "part-37.txt", &progress())?,
        fs::read(&inputs[37])?
    );
    verify(&archive, "", &progress())?;
    let target = t.path().join("extracted");
    extract(&archive, "", &target, None, &progress())?;
    for source in &inputs {
        assert_eq!(
            fs::read(source)?,
            fs::read(target.join(source.file_name().unwrap()))?
        );
    }
    Ok(())
}

#[test]
fn late_file_conflict_rolls_back_earlier_writes_and_implicit_parents() -> Result<()> {
    let t = tempdir()?;
    let archive = t.path().join("conflict.zip");
    let mut z = zip::ZipWriter::new(fs::File::create(&archive)?);
    let opts = zip::write::SimpleFileOptions::default();
    for i in 0..100 {
        z.start_file(format!("items/sub/{i}"), opts)?;
        z.write_all(b"payload")?;
    }
    z.start_file("items/sub/0/child", opts)?;
    z.write_all(b"conflict")?;
    z.finish()?;
    let target = t.path().join("out");
    assert!(extract(&archive, "", &target, None, &progress()).is_err());
    assert!(!target.try_exists()?);
    Ok(())
}
#[test]
fn tar_raw() -> Result<()> {
    roundtrip(Format::Tar, "")
}
#[test]
fn tar_gzip() -> Result<()> {
    roundtrip(Format::Tgz, "")
}
#[test]
fn tar_zstd() -> Result<()> {
    roundtrip(Format::Tzst, "")
}
#[test]
fn long_zstd_suffix_preserves_tar_members() -> Result<()> {
    let t = tempdir()?;
    let src = t.path().join("note.txt");
    fs::write(&src, "contents")?;
    let a = t.path().join("backup.tar.zst");
    create(&[src], &a, Format::Tzst, 3, "", &progress())?;
    let alias = t.path().join("backup.TAR.ZSTD");
    fs::rename(a, &alias)?;
    assert_eq!(inspect(&alias, "", &progress())?[0].name, "note.txt");
    assert_eq!(preview(&alias, "", "note.txt", &progress())?, b"contents");
    let dest = t.path().join("read");
    extract(&alias, "", &dest, None, &progress())?;
    assert_eq!(fs::read(dest.join("note.txt"))?, b"contents");
    assert_eq!(Format::detect(Path::new("note.zstd"))?, Format::Zst);
    Ok(())
}

#[test]
fn zip_with_current_directory_marker() -> Result<()> {
    let t = tempdir()?;
    let a = t.path().join("folder.zip");
    let mut writer = zip::ZipWriter::new(fs::File::create(&a)?);
    let opts = zip::write::SimpleFileOptions::default();
    writer.add_directory("./", opts)?;
    writer.start_file("./note", opts)?;
    writer.write_all(b"abc")?;
    writer.finish()?;
    let rows = inspect(&a, "", &progress())?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].name, "note");
    verify(&a, "", &progress())?;
    let dest = t.path().join("read");
    extract(&a, "", &dest, None, &progress())?;
    assert_eq!(fs::read(dest.join("note"))?, b"abc");
    Ok(())
}
#[test]
fn streams() -> Result<()> {
    let t = tempdir()?;
    let input = t.path().join("f");
    fs::write(&input, [1, 2, 3])?;
    for f in [Format::Gz, Format::Zst] {
        let a = t.path().join(format!("f.{}", f.suffix()));
        create(std::slice::from_ref(&input), &a, f, 3, "", &progress())?;
        let out = t.path().join(f.suffix());
        extract(&a, "", &out, None, &progress())?;
        assert_eq!(fs::read(out.join("f"))?, [1, 2, 3]);
        let file = fs::OpenOptions::new().write(true).open(&a)?;
        file.set_len(file.metadata()?.len() - 2)?;
        assert!(verify(&a, "", &progress()).is_err());
    }
    Ok(())
}
#[test]
fn rar_5() -> Result<()> {
    let a = Path::new("tests/hello.rar");
    let t = tempdir()?;
    let out = t.path().join("read");
    assert_eq!(inspect(a, "", &progress())?[0].name, "hello.txt");
    extract(a, "", &out, None, &progress())?;
    assert_eq!(fs::read(out.join("hello.txt"))?, b"VSEM archive test\n");
    Ok(())
}
#[test]
fn traversal_and_devices() -> Result<()> {
    let t = tempdir()?;
    let a = t.path().join("bad.zip");
    let out = t.path().join("dir");
    for name in [
        "../escape",
        "..\\escape",
        "/absolute",
        "C:\\file",
        "path/NUL.txt",
        "a:b",
        "CON",
        "com1.log",
        "bad./file",
    ] {
        let mut z = zip::ZipWriter::new(fs::File::create(&a)?);
        z.start_file("first", zip::write::SimpleFileOptions::default())?;
        z.write_all(b"ok")?;
        z.start_file(name, zip::write::SimpleFileOptions::default())?;
        z.write_all(b"bad")?;
        z.finish()?;
        assert!(extract(&a, "", &out, None, &progress()).is_err(), "{name}");
        assert!(!out.exists() && !t.path().join("escape").exists());
    }
    Ok(())
}
#[test]
fn existing_targets_and_cancel() -> Result<()> {
    let t = tempdir()?;
    let src = t.path().join("i");
    let a = t.path().join("o.zip");
    fs::write(&src, "keep")?;
    let p = progress();
    p.cancelled.store(true, Ordering::Relaxed);
    assert!(create(std::slice::from_ref(&src), &a, Format::Zip, 3, "", &p).is_err());
    assert!(!a.exists());
    fs::write(&a, "archive")?;
    assert!(
        create(
            std::slice::from_ref(&src),
            &a,
            Format::Zip,
            3,
            "",
            &progress()
        )
        .is_err()
    );
    assert_eq!(fs::read(a)?, b"archive");
    assert!(
        extract(
            Path::new("tests/hello.rar"),
            "",
            t.path(),
            None,
            &progress()
        )
        .is_err()
    );
    assert_eq!(fs::read(src)?, b"keep");
    Ok(())
}
#[test]
fn parallel_zip() -> Result<()> {
    let t = tempdir()?;
    let mut files = Vec::new();
    for i in 0..10 {
        let f = t.path().join(format!("data{i}"));
        fs::write(&f, vec![i; 130000])?;
        files.push(f)
    }
    let a = t.path().join("parallel.zip");
    create(&files, &a, Format::Zip, 3, "", &progress())?;
    verify(&a, "", &progress())?;
    assert_eq!(preview(&a, "", "data7", &progress())?, vec![7; 130000]);
    Ok(())
}

fn noise_bytes(len: usize) -> Vec<u8> {
    let mut seed = 123456789u32;
    (0..len)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed as u8
        })
        .collect()
}

#[test]
fn zip_bin_sampling_preserves_data_order_and_progress() -> Result<()> {
    use zip::CompressionMethod::{Deflated, Stored};
    let t = tempdir()?;
    let noise = noise_bytes(512 << 10);
    let mut mixed = noise.clone();
    mixed[192 << 10..320 << 10].fill(0);
    let input = [
        t.path().join("noise.BIN"),
        t.path().join("mixed.bin"),
        t.path().join("plain.bin"),
        t.path().join("periodic.bin"),
    ];
    fs::write(&input[0], &noise)?;
    fs::write(&input[1], mixed)?;
    fs::write(&input[2], vec![42; noise.len()])?;
    fs::write(&input[3], noise[..24 << 10].repeat(16))?;
    for (level, method) in [(5, Stored), (9, Deflated)] {
        let out = t.path().join(format!("files-{level}.zip"));
        let p = progress();
        create(&input, &out, Format::Zip, level, "", &p)?;
        assert_eq!(
            p.done.load(Ordering::Relaxed),
            3 * noise.len() as u64 + (384 << 10)
        );
        let zip = zip::ZipArchive::new(fs::File::open(&out)?)?;
        for (i, expected) in [method, Deflated, Deflated, Deflated]
            .into_iter()
            .enumerate()
        {
            let member = zip.by_index_data(i)?;
            assert_eq!(member.compression(), expected);
            assert_eq!(
                member.name_raw(),
                input[i].file_name().unwrap().as_encoded_bytes()
            );
        }
        let dest = t.path().join(format!("out-{level}"));
        extract(&out, "", &dest, None, &progress())?;
        for src in &input {
            assert_eq!(
                fs::read(src)?,
                fs::read(dest.join(src.file_name().unwrap()))?
            );
        }
    }
    Ok(())
}
#[test]
fn seven_bin_probe_preserves_matches_beyond_the_deflate_window() -> Result<()> {
    let t = tempdir()?;
    let input = t.path().join("data.BIN");
    let bytes = noise_bytes(96 << 10).repeat(4);
    fs::write(&input, &bytes)?;
    let archive = t.path().join("blocks.7z");
    let p = progress();
    create(&[input], &archive, Format::Seven, 5, "", &p)?;
    assert_eq!(p.done.load(Ordering::Relaxed), bytes.len() as u64);
    assert!(archive.metadata()?.len() < (bytes.len() / 2) as u64);
    assert_eq!(preview(&archive, "", "data.BIN", &progress())?, bytes);
    Ok(())
}
#[test]
fn plaintext_refused() -> Result<()> {
    let t = tempdir()?;
    let a = t.path().join("a.tar");
    assert!(
        create(
            &["tests/hello.rar".into()],
            &a,
            Format::Tar,
            2,
            "secret",
            &progress()
        )
        .is_err()
    );
    assert!(!a.exists());
    Ok(())
}
#[test]
fn auto_selects_format() {
    let files = ["tests/hello.rar".into()];
    assert_eq!(Format::Auto.resolve(&files, false), Format::Zip);
    assert_eq!(Format::Auto.resolve(&files, true), Format::Seven);
    assert_eq!(Format::Auto.resolve(&["tests".into()], false), Format::Tzst);
}
#[test]
fn independent_7zip() -> Result<()> {
    let Some(exe) = std::env::var_os("VSEM_7Z") else {
        return Ok(());
    };
    let t = tempdir()?;
    for f in [
        Format::Zip,
        Format::Seven,
        Format::Tar,
        Format::Tgz,
        Format::Tzst,
        Format::Zst,
        Format::Gz,
    ] {
        let file = t.path().join(format!("sample.{}", f.suffix()));
        let pass = if f.encrypted() { "test123" } else { "" };
        create(&["tests/hello.rar".into()], &file, f, 3, pass, &progress())?;
        let res = std::process::Command::new(&exe)
            .args(["t", "-ptest123"])
            .arg(&file)
            .output()?;
        assert!(
            res.status.success(),
            "{f:?}: {} {}",
            String::from_utf8_lossy(&res.stdout),
            String::from_utf8_lossy(&res.stderr)
        );
    }
    Ok(())
}

#[test]
fn actual_7zip_input_and_directory_compatibility() -> Result<()> {
    let Some(exe) = std::env::var_os("VSEM_7Z") else {
        return Ok(());
    };
    let t = tempdir()?;
    let src = t.path().join("pack");
    fs::create_dir_all(src.join("empty"))?;
    fs::write(src.join("data.txt"), "пример\n".repeat(250))?;
    fs::write(src.join("data2.txt"), "данные".repeat(60))?;
    fs::write(src.join("image.png"), vec![29; 4096])?;
    fs::write(src.join("zero"), "")?;
    for f in [Format::Zip, Format::Seven] {
        let external = t.path().join(format!("external.{}", f.suffix()));
        let mut cmd = std::process::Command::new(&exe);
        cmd.current_dir(t.path()).args(["a", "-ptest123"]);
        if f == Format::Zip {
            cmd.arg("-mem=AES256");
        } else {
            cmd.arg("-mhe=on");
        }
        assert!(cmd.arg(&external).arg("pack").output()?.status.success());
        let target = t.path().join(f.suffix());
        extract(&external, "test123", &target, None, &progress())?;
        assert_eq!(
            fs::read(target.join("pack/data.txt"))?,
            fs::read(src.join("data.txt"))?
        );
        assert!(target.join("pack/empty").is_dir());
        let ours = t.path().join(format!("our.{}", f.suffix()));
        create(
            std::slice::from_ref(&src),
            &ours,
            f,
            3,
            "test123",
            &progress(),
        )?;
        let unpacked = t.path().join(format!("from-ours-{}", f.suffix()));
        fs::create_dir(&unpacked)?;
        let res = std::process::Command::new(&exe)
            .current_dir(&unpacked)
            .args(["x", "-ptest123"])
            .arg(&ours)
            .output()?;
        assert!(
            res.status.success(),
            "{f:?}: {}",
            String::from_utf8_lossy(&res.stderr)
        );
        assert_eq!(
            fs::read(unpacked.join("pack/data.txt"))?,
            fs::read(src.join("data.txt"))?
        );
        assert!(unpacked.join("pack/empty").is_dir());
        assert!(unpacked.join("pack/zero").is_file());
        for name in ["data2.txt", "image.png"] {
            assert_eq!(
                fs::read(unpacked.join("pack").join(name))?,
                fs::read(src.join(name))?
            );
        }
    }
    Ok(())
}
#[test]
fn preview_cap_and_image() -> Result<()> {
    let t = tempdir()?;
    let a = t.path().join("art.zip");
    let img = Path::new("assets/app.png");
    let big = t.path().join("big.dat");
    fs::File::create(&big)?.set_len(MAX_PREVIEW + 1)?;
    create(
        &[img.to_path_buf(), big],
        &a,
        Format::Zip,
        3,
        "",
        &progress(),
    )?;
    assert_eq!(preview(&a, "", "app.png", &progress())?, fs::read(img)?);
    assert!(preview(&a, "", "big.dat", &progress()).is_err());
    Ok(())
}
#[test]
fn corrupted_zip_leaves_no_files() -> Result<()> {
    let t = tempdir()?;
    let a = t.path().join("data.zip");
    let mut z = zip::ZipWriter::new(fs::File::create(&a)?);
    z.start_file(
        "hello.txt",
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored),
    )?;
    z.write_all(b"payload")?;
    z.finish()?;
    let mut bytes = fs::read(&a)?;
    let idx = bytes.windows(7).position(|w| w == b"payload").unwrap();
    bytes[idx] ^= 1;
    fs::write(&a, bytes)?;
    let out = t.path().join("out");
    assert!(extract(&a, "", &out, None, &progress()).is_err());
    assert!(!out.exists());
    Ok(())
}
#[test]
fn compressed_rar_payload() -> Result<()> {
    let path = Path::new("tests/compressed.rar");
    assert_eq!(
        preview(path, "", "hello.txt", &progress())?,
        b"VSEM archive test\n".repeat(1024)
    );
    verify(path, "", &progress())?;
    Ok(())
}

#[test]
fn tar_requires_complete_end_marker_and_valid_stream() -> Result<()> {
    let t = tempdir()?;
    let a = t.path().join("broken.tar");
    let dest = t.path().join("out");
    let mut tar = tar::Builder::new(Vec::new());
    let mut header = tar::Header::new_gnu();
    header.set_size(3);
    header.set_mode(0o644);
    tar.append_data(&mut header, "note.txt", b"abc".as_slice())?;
    let bytes = tar.into_inner()?;
    for cut in [0, 512, 515, 1024, 1536, bytes.len() - 1] {
        fs::write(&a, &bytes[..cut])?;
        assert!(verify(&a, "", &progress()).is_err(), "length {cut}");
        assert!(inspect(&a, "", &progress()).is_err());
        assert!(extract(&a, "", &dest, None, &progress()).is_err());
        assert!(!dest.exists());
    }
    fs::write(&a, &bytes)?;
    let p = progress();
    verify(&a, "", &p)?;
    assert_eq!(p.done.load(Ordering::Relaxed), bytes.len() as u64);
    fs::write(&a, [0; 1024])?;
    assert!(inspect(&a, "", &progress())?.is_empty());
    verify(&a, "", &progress())?;
    for f in [Format::Tgz, Format::Tzst] {
        let out = t.path().join(format!("test.{}", f.suffix()));
        create(std::slice::from_ref(&a), &out, f, 3, "", &progress())?;
        let file = fs::OpenOptions::new().write(true).open(&out)?;
        file.set_len(file.metadata()?.len() - 1)?;
        assert!(verify(&out, "", &progress()).is_err());
        assert!(extract(&out, "", &dest, None, &progress()).is_err());
        assert!(!dest.exists());
    }
    Ok(())
}

#[test]
fn large_preview_error_and_cancel_leave_no_partial_output() -> Result<()> {
    let t = tempdir()?;
    let src = t.path().join("data.txt");
    let out = t.path().join("data.txt.gz");
    let dest = t.path().join("out");
    fs::File::create(&src)?.set_len(MAX_PREVIEW + 1)?;
    create(&[src], &out, Format::Gz, 1, "", &progress())?;
    let err = preview(&out, "", "data.txt", &progress()).unwrap_err();
    assert!(err.to_string().contains("лимит"), "{err}");
    let p = progress();
    p.cancelled.store(true, Ordering::Relaxed);
    assert!(extract(&out, "", &dest, None, &p).is_err());
    assert!(!dest.exists());
    Ok(())
}

#[test]
fn zip_directory_with_payload_is_not_a_valid_folder() -> Result<()> {
    let t = tempdir()?;
    let a = t.path().join("directory.zip");
    let mut z = zip::ZipWriter::new(fs::File::create(&a)?);
    z.start_file("directory/", zip::write::SimpleFileOptions::default())?;
    z.write_all(b"content")?;
    z.finish()?;
    assert!(verify(&a, "", &progress()).is_err());
    assert!(extract(&a, "", &t.path().join("unpacked"), None, &progress()).is_err());
    Ok(())
}

#[test]
fn zip_names_without_utf8_flag() -> Result<()> {
    let t = tempdir()?;
    for (raw, expected) in [
        ("Данные/Пример.txt".as_bytes(), "Данные/Пример.txt"),
        (b"caf\x82.txt".as_slice(), "café.txt"),
    ] {
        let file = t.path().join("names.zip");
        // macOS ditto stores UTF-8 without bit 11. Keep the CP437 fallback
        // for older archives whose file names are not valid UTF-8.
        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        writer.start_file(
            "x".repeat(raw.len()),
            zip::write::SimpleFileOptions::default(),
        )?;
        writer.write_all(b"ok")?;
        let mut bytes = writer.finish()?.into_inner();
        let central = bytes
            .windows(4)
            .position(|sig| sig == b"PK\x01\x02")
            .unwrap();
        for offset in [30, central + 46] {
            bytes[offset..offset + raw.len()].copy_from_slice(raw);
        }
        fs::write(&file, bytes)?;
        assert_eq!(inspect(&file, "", &progress())?[0].name, expected);
        assert_eq!(preview(&file, "", expected, &progress())?, b"ok");
        let out = t.path().join(format!("out-{}", raw.len()));
        extract(&file, "", &out, Some(expected), &progress())?;
        assert_eq!(fs::read(out.join(expected))?, b"ok");
    }
    Ok(())
}
