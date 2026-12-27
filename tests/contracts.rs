//! Локальные тесты публичного API. Только собственные файлы во временной папке.
use anyhow::Result;
use std::{fs, path::Path, sync::atomic::Ordering};
use tempfile::tempdir;
use vsem_winrar::{Format, MAX_PREVIEW, Progress, create, extract, inspect, preview, verify};

fn p() -> Progress {
    Progress::default()
}

fn write_archive(path: &Path, src: &Path, f: Format, pass: &str) -> Result<()> {
    create(&[src.to_owned()], path, f, 1, pass, &p())
}

#[test]
fn refuses_password_for_every_non_encrypting_writer() -> Result<()> {
    let t = tempdir()?;
    let src = t.path().join("one.txt");
    fs::write(&src, b"one")?;
    for f in [
        Format::Tar,
        Format::Tgz,
        Format::Tzst,
        Format::Gz,
        Format::Zst,
    ] {
        let archive = t.path().join(format!("one.{}", f.suffix()));
        assert!(write_archive(&archive, &src, f, "fixture-only").is_err());
        assert!(!archive.try_exists()?);
        write_archive(&archive, &src, f, "")?;
        verify(&archive, "", &p())?;
    }
    Ok(())
}

#[test]
fn encrypted_metadata_and_content_have_distinct_contracts() -> Result<()> {
    let t = tempdir()?;
    let src = t.path().join("отчёт.txt");
    fs::write(&src, "обычный текст")?;
    let pass = "локальный тест 012";
    for (f, file) in [(Format::Zip, "a.zip"), (Format::Auto, "b.7z")] {
        let a = t.path().join(file);
        write_archive(&a, &src, f, pass)?;
        let public_rows = inspect(&a, "", &p());
        if f == Format::Zip {
            assert_eq!(public_rows?[0].name, "отчёт.txt");
        } else {
            assert!(public_rows.is_err());
        }
        let rows = inspect(&a, pass, &p())?;
        assert_eq!(rows.len(), 1);
        let name = &rows[0].name;
        assert_eq!(name, "отчёт.txt");
        assert!(preview(&a, "", name, &p()).is_err());
        let out = t.path().join(format!("{file}-out"));
        assert!(extract(&a, "", &out, None, &p()).is_err());
        assert!(!out.try_exists()?);
        verify(&a, pass, &p())?;
        extract(&a, pass, &out, None, &p())?;
        assert_eq!(fs::read(out.join(name))?, fs::read(&src)?);
    }
    Ok(())
}

#[test]
fn zip_aes_roundtrip_for_empty_and_stored_members() -> Result<()> {
    let t = tempdir()?;
    let a = t.path().join("files.zip");
    let items = [t.path().join("empty.txt"), t.path().join("data.mp4")];
    fs::write(&items[0], [])?;
    fs::write(&items[1], b"test fixture")?;
    let pass = "test-only-8642";
    create(&items, &a, Format::Zip, 1, pass, &p())?;
    verify(&a, pass, &p())?;
    let out = t.path().join("read");
    extract(&a, pass, &out, None, &p())?;
    for src in items {
        let name = src.file_name().unwrap().to_str().unwrap();
        assert_eq!(preview(&a, pass, name, &p())?, fs::read(&src)?);
        assert_eq!(fs::read(out.join(name))?, fs::read(&src)?);
    }
    Ok(())
}

#[test]
fn cancellation_before_work_is_consistent_across_readers() -> Result<()> {
    let t = tempdir()?;
    let src = t.path().join("d");
    fs::write(&src, b"abc")?;
    let cancelled = p();
    cancelled.cancelled.store(true, Ordering::Relaxed);
    for f in [
        Format::Zip,
        Format::Seven,
        Format::Tar,
        Format::Tgz,
        Format::Tzst,
        Format::Gz,
        Format::Zst,
        Format::Rar,
    ] {
        let a = t.path().join(format!("d.{}", f.suffix()));
        if f == Format::Rar {
            fs::copy("tests/hello.rar", &a)?;
        } else {
            write_archive(&a, &src, f, "")?;
        }
        let rows = inspect(&a, "", &p())?;
        let name = &rows[0].name;
        let out = t.path().join("out");
        assert!(inspect(&a, "", &cancelled).is_err());
        assert!(verify(&a, "", &cancelled).is_err());
        assert!(preview(&a, "", name, &cancelled).is_err());
        assert!(extract(&a, "", &out, None, &cancelled).is_err());
        assert!(!out.try_exists()?);
        verify(&a, "", &p())?;
    }
    Ok(())
}

#[test]
fn missing_selection_rolls_back_only_the_new_directory() -> Result<()> {
    let t = tempdir()?;
    let src = t.path().join("note");
    fs::write(&src, b"keep")?;
    for f in [
        Format::Zip,
        Format::Seven,
        Format::Tar,
        Format::Tgz,
        Format::Tzst,
    ] {
        let a = t.path().join(format!("archive.{}", f.suffix()));
        write_archive(&a, &src, f, "")?;
        let out = t.path().join(f.suffix());
        assert!(extract(&a, "", &out, Some("absent"), &p()).is_err());
        assert!(!out.try_exists()?);
        extract(&a, "", &out, Some("note"), &p())?;
        fs::write(out.join("note"), b"user copy")?;
        assert!(extract(&a, "", &out, None, &p()).is_err());
        assert_eq!(fs::read(out.join("note"))?, b"user copy");
        assert_eq!(fs::read(&src)?, b"keep");
    }
    Ok(())
}

#[test]
fn preview_boundary_known_and_unknown_length() -> Result<()> {
    assert_eq!(MAX_PREVIEW, 8 * 1024 * 1024);
    let t = tempdir()?;
    let src = t.path().join("data.bin");
    for n in [MAX_PREVIEW, MAX_PREVIEW + 1] {
        fs::File::create(&src)?.set_len(n)?;
        for f in [Format::Zip, Format::Gz, Format::Zst] {
            let a = t.path().join(format!("{n}.{}", f.suffix()));
            write_archive(&a, &src, f, "")?;
            let row = inspect(&a, "", &p())?.remove(0);
            assert_eq!(row.size, (f == Format::Zip).then_some(n));
            let bytes = preview(&a, "", &row.name, &p());
            if n == MAX_PREVIEW {
                assert_eq!(bytes?.len() as u64, n);
            } else {
                assert!(bytes.is_err());
            }
            verify(&a, "", &p())?;
        }
    }
    Ok(())
}

#[test]
fn wrong_extension_and_existing_archive_leave_originals_intact() -> Result<()> {
    let t = tempdir()?;
    let src = t.path().join("data.txt");
    fs::write(&src, b"original")?;
    let a = t.path().join("keep.7z");
    assert!(write_archive(&a, &src, Format::Zip, "").is_err());
    assert!(!a.try_exists()?);
    fs::write(&a, b"other original")?;
    assert!(write_archive(&a, &src, Format::Seven, "").is_err());
    assert_eq!(fs::read(a)?, b"other original");
    assert_eq!(fs::read(src)?, b"original");
    Ok(())
}
