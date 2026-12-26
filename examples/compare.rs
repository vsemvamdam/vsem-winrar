//! Repeatable ZIP benchmark using disposable input and byte-for-byte verification.
use anyhow::{Result, ensure};
use std::{ffi::OsString, fs, path::Path, process::Command, time::Instant};
use vsem_winrar::{Format, Progress, create, extract};
fn main() -> Result<()> {
    let t = tempfile::tempdir()?;
    let root = t.path();
    let mut list = Vec::new();
    let mut seed = 2105u32;
    for i in 0..12 {
        let file = root.join(format!("data{i}.bin"));
        let mut data = vec![0; 2 << 20];
        for (j, b) in data.iter_mut().enumerate() {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            *b = if i % 3 == 0 {
                (seed >> 24) as u8
            } else {
                b"Archive, folder, file 0123456789\n"[j % 32]
            };
        }
        fs::write(&file, &data)?;
        list.push(file);
    }
    println!("ZIP: 24 MiB / 12 files / 3 runs / median / milliseconds");
    println!("tool\tcreate_ms\textract_ms\tbytes");
    for (tool, var) in [
        ("VSEM", ""),
        ("7-Zip", "VSEM_7Z"),
        ("WinRAR", "VSEM_WINRAR"),
        ("WinZip", "VSEM_WZZIP"),
    ] {
        let exe = std::env::var_os(var).unwrap_or_default();
        let wz = std::env::var_os("VSEM_WZUNZIP").unwrap_or_default();
        if tool != "VSEM" && (exe.is_empty() || (tool == "WinZip" && wz.is_empty())) {
            println!("{tool}\tskipped");
            continue;
        }
        let mut times = vec![];
        let mut reads = vec![];
        let mut len = 0;
        for i in 0..3 {
            let out = root.join(format!("{tool}{i}.zip"));
            let dest = root.join(format!("{tool}{i}"));
            let start = Instant::now();
            let run = |exe: &OsString, args: &[&str], dir: &Path, pack: bool| -> Result<()> {
                let mut cmd = Command::new(exe);
                cmd.current_dir(dir).args(args).arg(&out);
                if pack {
                    for input in &list {
                        cmd.arg(input.file_name().unwrap());
                    }
                }
                ensure!(cmd.output()?.status.success(), "{tool} command failed");
                Ok(())
            };
            match tool {
                "VSEM" => create(&list, &out, Format::Zip, 5, "", &Progress::default())?,
                "7-Zip" => run(&exe, &["a", "-tzip", "-mx=5"], root, true)?,
                "WinRAR" => run(&exe, &["a", "-afzip", "-m3", "-ibck"], root, true)?,
                _ => run(&exe, &[], root, true)?,
            }
            times.push(start.elapsed().as_millis());
            len = out.metadata()?.len();
            if tool != "VSEM" {
                fs::create_dir(&dest)?
            }
            let start = Instant::now();
            match tool {
                "VSEM" => extract(&out, "", &dest, None, &Progress::default())?,
                "7-Zip" => run(&exe, &["x"], &dest, false)?,
                "WinRAR" => run(&exe, &["x", "-ibck"], &dest, false)?,
                _ => run(&wz, &[], &dest, false)?,
            }
            reads.push(start.elapsed().as_millis());
            for input in &list {
                ensure!(
                    fs::read(input)? == fs::read(dest.join(input.file_name().unwrap()))?,
                    "{tool}: mismatch"
                )
            }
            fs::remove_dir_all(&dest)?;
            fs::remove_file(out)?;
        }
        times.sort();
        reads.sort();
        println!("{tool}\t{}\t{}\t{len}", times[1], reads[1]);
    }
    Ok(())
}
