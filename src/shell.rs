use std::{path::Path, process::Command};
pub fn folder(p: &Path) -> std::io::Result<()> {
    let command = if cfg!(windows) {
        "explorer.exe"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    Command::new(command).arg(p.canonicalize()?).spawn()?;
    Ok(())
}
#[cfg(windows)]
pub fn menu(enable: bool) -> anyhow::Result<()> {
    use std::os::windows::process::CommandExt;
    let exe = std::env::current_exe()?;
    let exe = exe
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("Путь к приложению должен быть в Unicode"))?;
    let reg = |args: &[&str]| -> anyhow::Result<bool> {
        let r = Command::new("reg.exe")
            .creation_flags(0x08000000)
            .args(args)
            .output()?;
        Ok(r.status.success())
    };
    let changes = [
        ("*", "Pack", "Сжать в VSEM WinRAR", "--pack"),
        ("Directory", "Pack", "Сжать в VSEM WinRAR", "--pack"),
        ("*", "Browse", "Открыть в VSEM WinRAR", "--open"),
        ("*", "Extract", "Извлечь в папку • VSEM WinRAR", "--extract"),
    ];
    for (class, id, title, action) in changes {
        let key = format!(r"HKCU\Software\Classes\{class}\shell\VsemArchive{id}");
        if !enable {
            if reg(&["query", &key])? {
                anyhow::ensure!(
                    reg(&["delete", &key, "/f"])?,
                    "Не удалось убрать пункт меню"
                )
            }
            continue;
        }
        let add = |k: &str, v: &str| reg(&["add", k, "/ve", "/d", v, "/f"]);
        anyhow::ensure!(
            add(&key, title)?
                && reg(&[
                    "add",
                    &key,
                    "/v",
                    "Icon",
                    "/d",
                    &format!("\"{exe}\",0"),
                    "/f"
                ])?
                && add(
                    &format!(r"{key}\command"),
                    &format!("\"{exe}\" {action} \"%1\"")
                )?,
            "Не удалось изменить меню Проводника"
        );
        if class == "*" && action != "--pack" {
            let filter = [
                ".zip", ".7z", ".rar", ".tar", ".gz", ".tgz", ".zst", ".zstd", ".tzst",
            ]
            .map(|s| format!("System.FileExtension:={s}"))
            .join(" OR ");
            anyhow::ensure!(
                reg(&["add", &key, "/v", "AppliesTo", "/d", &filter, "/f"])?,
                "Не удалось задать расширения"
            );
        }
    }
    Ok(())
}
