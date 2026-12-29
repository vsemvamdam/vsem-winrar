use crate::shell;
use anyhow::{Context as _, Result};
use eframe::egui::{self as eg, *};
use rfd::FileDialog;
use std::{
    collections::HashSet,
    ffi::OsString,
    path::{Path, PathBuf},
    sync::{atomic::Ordering::Relaxed, mpsc},
    time::{Duration, Instant},
};
use vsem_winrar::{self as core, Entry, Format, Progress};
use zeroize::{Zeroize, Zeroizing};

const BG: Color32 = Color32::from_rgb(18, 20, 25);
const PANEL: Color32 = Color32::from_rgb(27, 30, 37);
const SOFT: Color32 = Color32::from_rgb(38, 42, 52);
const LINE: Color32 = Color32::from_rgb(54, 58, 68);
const MUTED: Color32 = Color32::from_rgb(164, 172, 189);
const INK: Color32 = Color32::from_rgb(244, 242, 235);
const HONEY: Color32 = Color32::from_rgb(255, 182, 89);
const GREEN: Color32 = Color32::from_rgb(111, 218, 172);
const BAD: Color32 = Color32::from_rgb(255, 136, 127);
const READ_KEY: &str = "archive-password";
const WRITE_KEY: &str = "create-password";

fn forget_field(ctx: &eg::Context, key: &str, value: &mut Zeroizing<String>) {
    value.zeroize();
    TextEdit::store_state(ctx, Id::new(key), Default::default());
}

fn password_field(
    ui: &mut Ui,
    key: &str,
    value: &mut Zeroizing<String>,
    width: f32,
    hint: &str,
) -> Response {
    let id = Id::new(key);
    let response = ui.add_sized(
        [width, 34.],
        TextEdit::singleline(&mut **value)
            .id(id)
            .password(true)
            .hint_text(hint)
            .margin(8),
    );
    // Masking blocks copying but the editor still tracks undo snapshots.
    if let Some(mut state) = TextEdit::load_state(ui.ctx(), id) {
        state.clear_undoer();
        TextEdit::store_state(ui.ctx(), id, state);
    }
    response
}

fn open_shortcut(ctx: &eg::Context) -> bool {
    // Use modifiers at key-down even when Command was released before this frame.
    ctx.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::O))
}

fn size(n: u64) -> String {
    let mut x = n as f64;
    for unit in ["Б", "КБ", "МБ", "ГБ", "ТБ"] {
        if x < 1024. {
            return if unit == "Б" {
                format!("{n} Б")
            } else {
                format!("{x:.1} {unit}")
            };
        }
        x /= 1024.;
    }
    format!("{n} Б")
}
fn name(p: &Path) -> String {
    p.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string()
}
fn stem(p: &Path) -> String {
    let mut n = name(p);
    for ext in [".tar.zst", ".tar.zstd", ".tar.gz"] {
        if n.to_ascii_lowercase().ends_with(ext) {
            n.truncate(n.len() - ext.len());
            return n;
        }
    }
    p.file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string()
}
fn target(base: &Path, source: &Path) -> PathBuf {
    let stem = stem(source);
    let stem = if stem.trim_matches(['.', ' ']).is_empty() {
        "Archive"
    } else {
        &stem
    };
    let mut p = base.join(stem);
    let mut i = 1;
    while p.exists() {
        i += 1;
        p = base.join(format!("{stem} ({i})"))
    }
    p
}
fn action(ui: &mut Ui, label: &str, width: f32, on: bool) -> bool {
    let text = RichText::new(label)
        .size(15.)
        .color(if on { BG } else { INK })
        .strong();
    ui.add_sized(
        [width, 36.],
        Button::new(text)
            .fill(if on { HONEY } else { SOFT })
            .corner_radius(8)
            .stroke(Stroke::NONE),
    )
    .on_hover_cursor(CursorIcon::PointingHand)
    .clicked()
}
fn label(ui: &mut Ui, s: &str) {
    ui.label(RichText::new(s).size(13.).color(MUTED));
}
fn title(ui: &mut Ui, s: &str) {
    ui.label(RichText::new(s).size(23.).strong().color(INK));
}
fn panel() -> Frame {
    Frame::new().fill(PANEL).corner_radius(14).inner_margin(20)
}
fn folder_art(ui: &mut Ui) {
    let (rect, _) = ui.allocate_exact_size(vec2(118., 94.), Sense::hover());
    let p = ui.painter();
    let at = |x, y| rect.min + vec2(x, y);
    let block = |x, y, w, h, c| p.rect_filled(Rect::from_min_size(at(x, y), vec2(w, h)), 6, c);
    block(9., 19., 42., 25., Color32::from_rgb(193, 115, 41));
    block(9., 27., 100., 60., Color32::from_rgb(193, 115, 41));
    block(26., 7., 68., 55., Color32::from_rgb(159, 170, 182));
    block(19., 15., 78., 50., Color32::from_rgb(239, 227, 201));
    block(6., 35., 106., 54., HONEY);
    for i in 0..5 {
        block(54. + (i % 2) as f32 * 5., 35. + i as f32 * 5., 6., 4., BG);
    }
    p.rect_stroke(
        Rect::from_min_size(at(53., 61.), vec2(13., 17.)),
        3,
        Stroke::new(3., BG),
        StrokeKind::Inside,
    );
}

struct Input {
    path: PathBuf,
    dir: bool,
    hint: String,
    prefer_tar: bool,
}
enum Output {
    Added(Vec<Input>),
    List(Vec<Entry>),
    Saved(PathBuf, bool),
    Info(String),
    Text(String),
    Picture(ColorImage),
}
enum Preview {
    Text(String),
    Picture(TextureHandle),
}
struct Running {
    rx: mpsc::Receiver<Result<Output>>,
    p: Progress,
    start: Instant,
    label: &'static str,
}
pub struct App {
    logo: TextureHandle,
    pack: bool,
    inputs: Vec<Input>,
    archive: Option<PathBuf>,
    archive_ready: bool,
    large_tar: bool,
    rows: Vec<Entry>,
    selected: Option<usize>,
    preview: Option<Preview>,
    search: String,
    matches: Option<Vec<usize>>,
    format: Format,
    level: u32,
    password: Zeroizing<String>,
    read_password: Zeroizing<String>,
    result: Option<PathBuf>,
    created: Option<PathBuf>,
    job: Option<Running>,
    message: String,
    error: bool,
    help: bool,
    pending_extract: bool,
    total_size: Option<u64>,
}
impl App {
    pub fn new(ctx: &eg::Context, mut args: Vec<OsString>) -> Self {
        let mut style = (*ctx.style()).clone();
        style.visuals = Visuals::dark();
        style.visuals.override_text_color = Some(INK);
        style.visuals.panel_fill = BG;
        style.visuals.extreme_bg_color = BG;
        style.visuals.widgets.hovered.bg_stroke = Stroke::new(1., HONEY);
        style.visuals.widgets.active.bg_fill = HONEY;
        style.visuals.widgets.inactive.bg_fill = SOFT;
        style.visuals.selection.bg_fill = Color32::from_rgb(112, 76, 45);
        style.visuals.selection.stroke = Stroke::new(1., HONEY);
        style.spacing.item_spacing = vec2(8., 8.);
        style.spacing.button_padding = vec2(10., 6.);
        style
            .text_styles
            .insert(TextStyle::Body, FontId::proportional(15.));
        style
            .text_styles
            .insert(TextStyle::Button, FontId::proportional(15.));
        ctx.set_style(style);
        let icon = image::load_from_memory(include_bytes!("../assets/app.png"))
            .unwrap()
            .to_rgba8();
        let logo = ctx.load_texture(
            "VSEM",
            ColorImage::from_rgba_unmultiplied([256, 256], &icon),
            Default::default(),
        );
        let mut app = Self {
            logo,
            pack: true,
            inputs: vec![],
            archive: None,
            archive_ready: false,
            large_tar: false,
            rows: vec![],
            selected: None,
            preview: None,
            search: String::new(),
            matches: None,
            format: Format::Auto,
            level: 5,
            password: Default::default(),
            read_password: Default::default(),
            result: None,
            created: None,
            job: None,
            message: "Готово к работе".into(),
            error: false,
            help: false,
            pending_extract: false,
            total_size: None,
        };
        let flag = args
            .first()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string();
        if matches!(flag.as_str(), "--pack" | "--open" | "--extract") {
            args.remove(0);
        }
        let mut paths: Vec<_> = args.into_iter().map(PathBuf::from).collect();
        if paths.len() == 1
            && flag != "--pack"
            && Format::detect(&paths[0]).is_ok()
            && paths[0].is_file()
        {
            app.pending_extract = flag == "--extract";
            app.open(ctx, paths.remove(0));
        } else if !paths.is_empty() {
            app.add(ctx, paths);
        }
        app
    }
    fn start(
        &mut self,
        ctx: &eg::Context,
        label: &'static str,
        f: impl FnOnce(&Progress) -> Result<Output> + Send + 'static,
    ) {
        if self.job.is_some() {
            return;
        }
        self.result = None;
        self.created = None;
        self.error = false;
        let (tx, rx) = mpsc::channel();
        let p = Progress::default();
        let worker = p.clone();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(f(&worker));
            ctx.request_repaint();
        });
        self.job = Some(Running {
            rx,
            p,
            start: Instant::now(),
            label,
        })
    }
    fn finish(&mut self, ctx: &eg::Context) {
        let Some(job) = &self.job else { return };
        let res = match job.rx.try_recv() {
            Ok(v) => v,
            Err(mpsc::TryRecvError::Empty) => {
                ctx.request_repaint_after(Duration::from_millis(100));
                return;
            }
            Err(_) => Err(anyhow::anyhow!("Обработка прервана")),
        };
        let duration = job.start.elapsed().as_secs_f32();
        let cancelled = job.p.cancelled.load(Relaxed);
        self.job = None;
        if cancelled
            && matches!(
                res,
                Ok(Output::List(_) | Output::Text(_) | Output::Picture(_))
            )
        {
            self.pending_extract = false;
            self.message = "Операция отменена".into();
            return;
        }
        match res {
            Ok(Output::Added(files)) => {
                self.inputs.extend(files);
                self.message = format!("Выбрано объектов  ·  {}", self.inputs.len());
            }
            Err(e) => {
                self.pending_extract = false;
                self.large_tar = e.is::<core::TarListLimit>();
                self.error = !cancelled || e.is::<core::RollbackFailure>();
                self.message = if !self.error {
                    "Операция отменена".into()
                } else {
                    format!("Ошибка: {e:#}")
                };
            }
            Ok(Output::List(rows)) => {
                self.archive_ready = true;
                self.total_size = rows.iter().map(|s| s.size).sum();
                self.message = format!("Архив открыт  ·  {} объектов", rows.len());
                self.rows = rows;
                if std::mem::take(&mut self.pending_extract) && !cancelled {
                    self.unpack(ctx, false, true)
                }
            }
            Ok(Output::Saved(path, is_pack)) => {
                self.result = if is_pack {
                    path.parent().map(Path::to_path_buf)
                } else {
                    Some(path.clone())
                };
                self.message = format!(
                    "{} за {duration:.1} с  ·  {}",
                    if is_pack {
                        "Архив создан"
                    } else {
                        "Извлечено"
                    },
                    path.display()
                );
                if is_pack {
                    forget_field(ctx, WRITE_KEY, &mut self.password);
                    self.created = Some(path);
                }
            }
            Ok(Output::Info(s)) => self.message = s,
            Ok(Output::Text(t)) => {
                self.preview = Some(Preview::Text(t));
                self.message = "Предпросмотр".into()
            }
            Ok(Output::Picture(im)) => {
                self.preview = Some(Preview::Picture(ctx.load_texture(
                    "preview",
                    im,
                    Default::default(),
                )));
                self.message = "Предпросмотр".into()
            }
        }
    }
    fn clear_list(&mut self) {
        self.archive_ready = false;
        self.large_tar = false;
        self.rows.clear();
        self.search.zeroize();
        self.matches = None;
        self.selected = None;
        if let Some(Preview::Text(text)) = &mut self.preview {
            text.zeroize();
        }
        self.preview = None;
        self.total_size = None;
    }
    fn close_archive(&mut self, ctx: &eg::Context) {
        if self.job.is_some() {
            return;
        }
        forget_field(ctx, READ_KEY, &mut self.read_password);
        TextEdit::store_state(ctx, Id::new("archive-search"), Default::default());
        self.clear_list();
        self.archive = None;
        self.pending_extract = false;
        self.result = None;
        self.created = None;
        self.message = "Архив закрыт".into();
        self.error = false;
    }
    fn open(&mut self, ctx: &eg::Context, path: PathBuf) {
        if self.job.is_some() {
            return;
        }
        if self.archive.as_ref() != Some(&path) {
            forget_field(ctx, READ_KEY, &mut self.read_password);
        }
        TextEdit::store_state(ctx, Id::new("archive-search"), Default::default());
        self.pack = false;
        self.clear_list();
        self.archive = Some(path.clone());
        let pw = self.read_password.clone();
        self.start(ctx, "Читаю архив", move |p| {
            Ok(Output::List(core::inspect(&path, &pw, p)?))
        })
    }
    fn choose(&mut self, ctx: &eg::Context) {
        if let Some(path) = FileDialog::new()
            .add_filter(
                "Архивы",
                &[
                    "zip", "7z", "rar", "tar", "gz", "zst", "zstd", "tgz", "tzst",
                ],
            )
            .pick_file()
        {
            self.pending_extract = false;
            self.open(ctx, path)
        }
    }
    fn unpack(&mut self, ctx: &eg::Context, one: bool, beside: bool) {
        if !self.archive_ready {
            return;
        }
        let Some(path) = self.archive.clone() else {
            return;
        };
        let base = if beside {
            path.parent().map(Path::to_owned)
        } else {
            FileDialog::new()
                .set_title("Родительская папка для извлечения")
                .pick_folder()
        };
        let Some(base) = base else { return };
        let item = if one {
            let Some(i) = self.selected else { return };
            Some(self.rows[i].name.clone())
        } else {
            None
        };
        let pw = self.read_password.clone();
        self.start(ctx, "Извлекаю", move |p| {
            let dest = target(&base, &path);
            core::extract(&path, &pw, &dest, item.as_deref(), p)?;
            Ok(Output::Saved(dest, false))
        })
    }
    fn show_file(&mut self, ctx: &eg::Context, index: usize) {
        self.selected = Some(index);
        self.preview = None;
        let e = &self.rows[index];
        if e.dir || e.size.is_some_and(|s| s > core::MAX_PREVIEW) {
            return;
        }
        let entry = e.name.clone();
        let Some(path) = self.archive.clone() else {
            return;
        };
        let pwd = self.read_password.clone();
        self.start(ctx, "Предпросмотр", move |p| {
            let data = core::preview(&path, &pwd, &entry, p)?;
            p.check()?;
            if image::guess_format(&data).is_ok() {
                let mut reader =
                    image::ImageReader::new(std::io::Cursor::new(data)).with_guessed_format()?;
                let mut limits = image::Limits::default();
                limits.max_image_width = Some(8192);
                limits.max_image_height = Some(8192);
                // Leave room for a 1024px thumbnail, RGBA conversion and the UI copy.
                limits.max_alloc = Some(48 << 20);
                reader.limits(limits);
                let pic = reader
                    .decode()
                    .context("Изображение слишком большое или не поддерживается")?;
                p.check()?;
                let pic = pic.thumbnail(1024, 1024).to_rgba8();
                p.check()?;
                return Ok(Output::Picture(ColorImage::from_rgba_unmultiplied(
                    [pic.width() as usize, pic.height() as usize],
                    &pic,
                )));
            }
            let msg = if let Ok(txt) = std::str::from_utf8(&data)
                && !txt.contains('\0')
            {
                txt.chars().take(16384).collect()
            } else {
                data.chunks(8)
                    .take(64)
                    .map(|row| row.iter().map(|b| format!("{b:02x} ")).collect::<String>() + "\n")
                    .collect()
            };
            Ok(Output::Text(msg))
        })
    }
    fn resolved(&self) -> Format {
        match self.format {
            Format::Auto if !self.password.is_empty() => Format::Seven,
            Format::Auto if self.inputs.iter().any(|p| p.prefer_tar) => Format::Tzst,
            Format::Auto => Format::Zip,
            other => other,
        }
    }
    fn save(&mut self, ctx: &eg::Context) {
        if self.inputs.is_empty() {
            return;
        }
        let format = self.resolved();
        let first = &self.inputs[0].path;
        let file = if self.inputs.len() > 1 {
            "Archive".to_string()
        } else if matches!(format, Format::Zst | Format::Gz) || self.inputs[0].dir {
            name(first)
        } else {
            stem(first)
        };
        let d = FileDialog::new()
            .set_title("Сохранить архив")
            .set_file_name(format!("{file}.{}", format.suffix()));
        let d = if let Some(dir) = first.parent() {
            d.set_directory(dir)
        } else {
            d
        };
        if let Some(mut out) = d.set_title("Сохранить новый архив").save_file() {
            if Format::detect(&out).ok() != Some(format) {
                let mut s = out.into_os_string();
                s.push(format!(".{}", format.suffix()));
                out = PathBuf::from(s);
            }
            let paths: Vec<_> = self.inputs.iter().map(|input| input.path.clone()).collect();
            let level = self.level;
            let pw = self.password.clone();
            self.start(ctx, "Создаю архив", move |p| {
                core::create(&paths, &out, format, level, &pw, p)?;
                Ok(Output::Saved(out, true))
            })
        }
    }
    fn add(&mut self, ctx: &eg::Context, paths: Vec<PathBuf>) {
        self.pack = true;
        let mut seen: HashSet<_> = self.inputs.iter().map(|i| i.path.clone()).collect();
        self.start(
            ctx,
            "Читаю сведения о файлах",
            move |p| {
                let mut inputs = Vec::new();
                for path in paths {
                    p.check()?;
                    if !seen.insert(path.clone()) {
                        continue;
                    }
                    let meta = path
                        .symlink_metadata()
                        .with_context(|| format!("Не удалось прочитать {}", path.display()))?;
                    anyhow::ensure!(
                        meta.is_file() || meta.is_dir(),
                        "Ссылка или специальный файл: {}",
                        path.display()
                    );
                    let dir = meta.is_dir();
                    inputs.push(Input {
                        prefer_tar: core::prefers_tar_zst(&path, &meta),
                        hint: if dir {
                            "Папка".into()
                        } else {
                            size(meta.len())
                        },
                        path,
                        dir,
                    });
                }
                p.check()?;
                Ok(Output::Added(inputs))
            },
        )
    }
    fn top(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            ui.image((self.logo.id(), vec2(43., 43.)));
            ui.label(RichText::new("VSEM").size(23.).strong().color(HONEY));
            ui.label(RichText::new("WinRAR").size(23.).strong());
            ui.add_space(28.);
            if action(ui, "Создать", 112., self.pack) {
                self.pack = true
            }
            if action(ui, "Открыть", 112., !self.pack) {
                self.pack = false;
                if self.archive.is_none() || !self.archive_ready {
                    self.choose(ui.ctx())
                }
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if action(ui, "Настройки", 108., false) {
                    self.help = true
                }
                ui.add_space(6.);
                ui.label(RichText::new("Локально").color(GREEN).size(14.));
                let (dot, _) = ui.allocate_exact_size(vec2(8., 8.), Sense::hover());
                ui.painter().circle_filled(dot.center(), 3.5, GREEN);
            });
        });
    }
    fn inputs_ui(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            title(ui, "Новый архив");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if !self.inputs.is_empty() && ui.button("Очистить").clicked() {
                    self.inputs.clear()
                }
            });
        });
        if self.inputs.is_empty() {
            ui.add_space(((ui.available_height() - 255.) * 0.46).max(0.));
            ui.vertical_centered(|ui| {
                folder_art(ui);
                ui.add_space(12.);
                ui.label(RichText::new("Перетащите файлы сюда").size(21.).strong());
                label(ui, "Или выберите их на компьютере");
                ui.add_space(12.);
                ui.horizontal(|ui| {
                    ui.add_space((ui.available_width() - 252.) / 2.);
                    if action(ui, "+  Файлы", 118., true)
                        && let Some(v) = FileDialog::new().pick_files()
                    {
                        self.add(ui.ctx(), v)
                    }
                    if action(ui, "+  Папка", 118., false)
                        && let Some(p) = FileDialog::new().pick_folder()
                    {
                        self.add(ui.ctx(), vec![p])
                    }
                });
            });
        } else {
            ui.horizontal(|ui| {
                if action(ui, "+  Файлы", 105., false)
                    && let Some(v) = FileDialog::new().pick_files()
                {
                    self.add(ui.ctx(), v)
                }
                if action(ui, "+  Папка", 105., false)
                    && let Some(p) = FileDialog::new().pick_folder()
                {
                    self.add(ui.ctx(), vec![p])
                }
                label(ui, &format!("Выбрано  ·  {}", self.inputs.len()));
            });
            ui.separator();
            let mut remove = None;
            ScrollArea::vertical().id_salt("inputs").show_rows(
                ui,
                36.,
                self.inputs.len(),
                |ui, range| {
                    for i in range {
                        let input = &self.inputs[i];
                        let path = &input.path;
                        ui.horizontal(|ui| {
                            ui.add_sized(
                                [ui.available_width() - 146., 34.],
                                Label::new(name(path)).truncate().halign(Align::Min),
                            )
                            .on_hover_text(path.display().to_string());
                            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                if ui.button(" × ").clicked() {
                                    remove = Some(i)
                                }
                                label(ui, &input.hint);
                            });
                        });
                    }
                },
            );
            if let Some(i) = remove {
                self.inputs.remove(i);
            }
        }
    }
    fn options(&mut self, ui: &mut Ui) {
        title(ui, "Параметры");
        ui.add_space(5.);
        label(ui, "Формат архива");
        for row in Format::CREATE.chunks(4) {
            ui.horizontal(|ui| {
                let width = (ui.available_width() - 24.) / 4.;
                for &f in row {
                    let caption = if f == Format::Auto {
                        "Авто".into()
                    } else {
                        f.suffix().to_uppercase()
                    };
                    let on = self.format == f;
                    if ui
                        .add_sized(
                            [width, 31.],
                            Button::new(RichText::new(caption).size(13.).color(if on {
                                HONEY
                            } else {
                                INK
                            }))
                            .fill(if on {
                                Color32::from_rgb(63, 47, 34)
                            } else {
                                SOFT
                            })
                            .corner_radius(6)
                            .stroke(if on {
                                Stroke::new(1., HONEY)
                            } else {
                                Stroke::NONE
                            }),
                        )
                        .clicked()
                    {
                        self.format = f
                    }
                }
            });
        }
        let fmt = self.resolved();
        let invalid_stream = matches!(fmt, Format::Gz | Format::Zst)
            && !self.inputs.is_empty()
            && (self.inputs.len() != 1 || self.inputs[0].dir);
        let explanation = match fmt {
            Format::Gz | Format::Zst => "Один файл, имя берётся из названия архива",
            Format::Tar => "Объединить файлы без сжатия",
            Format::Tgz => "TAR.GZ для папок и наборов файлов",
            Format::Seven => "7Z  ·  LZMA2, с паролем скрывает имена",
            Format::Tzst => "TAR.ZST  ·  быстрое сжатие папок",
            _ => "ZIP  ·  для обмена между устройствами",
        };
        if invalid_stream {
            ui.colored_label(
                BAD,
                "Для папки или нескольких файлов выберите TAR.GZ или TAR.ZST",
            );
        } else {
            label(ui, explanation);
        }
        ui.add_space(4.);
        ui.separator();
        ui.horizontal(|ui| {
            label(ui, "Сжатие");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let t = match self.level {
                    1..=3 => "Быстрее",
                    4..=6 => "Баланс",
                    _ => "Компактнее",
                };
                ui.label(RichText::new(t).size(14.).color(HONEY));
            });
        });
        ui.spacing_mut().slider_width = ui.available_width() - 6.;
        ui.add_enabled(
            fmt != Format::Tar,
            Slider::new(
                &mut self.level,
                1..=if fmt == Format::Seven { 7 } else { 9 },
            )
            .show_value(false),
        );
        ui.add_space(5.);
        if self.format.encrypted() {
            label(ui, "Пароль   ·   AES-256");
            password_field(
                ui,
                WRITE_KEY,
                &mut self.password,
                ui.available_width(),
                "Без пароля",
            );
            if self.resolved() == Format::Zip && !self.password.is_empty() {
                label(ui, "Имена файлов в ZIP останутся видны")
            }
        } else if !self.password.is_empty() {
            ui.colored_label(BAD, "Этот формат не поддерживает пароль");
            if ui.button("Убрать пароль").clicked() {
                forget_field(ui.ctx(), WRITE_KEY, &mut self.password)
            }
        } else {
            label(ui, "Для шифрования выберите ZIP или 7Z")
        }
        ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
            let can = !invalid_stream
                && !self.inputs.is_empty()
                && (self.password.is_empty() || self.format.encrypted());
            ui.add_enabled_ui(can, |ui| {
                if action(ui, "Создать архив", ui.available_width(), true) {
                    self.save(ui.ctx())
                }
            });
        });
    }
    fn browse(&mut self, ui: &mut Ui) {
        let Some(path) = self.archive.clone() else {
            ui.add_space(90.);
            ui.vertical_centered(|ui| {
                folder_art(ui);
                ui.add_space(8.);
                title(ui, "Откройте архив");
                label(ui, "ZIP, 7z, RAR, TAR, GZ и ZST");
                if action(ui, "Выбрать архив", 170., true) {
                    self.choose(ui.ctx())
                }
            });
            return;
        };
        ui.horizontal(|ui| {
            ui.add_sized(
                [ui.available_width() - 235., 36.],
                Label::new(RichText::new(name(&path)).size(20.).strong())
                    .truncate()
                    .halign(Align::Min),
            )
            .on_hover_text(path.display().to_string());
            if action(ui, "Другой…", 108., false) {
                self.choose(ui.ctx())
            }
            if action(ui, "Закрыть", 100., false) {
                self.close_archive(ui.ctx())
            }
        });
        if self.archive.is_none() {
            return;
        }
        ui.horizontal(|ui| {
            if ui
                .add_sized(
                    [
                        ui.available_width()
                            - if self.total_size.is_some() {
                                135.
                            } else {
                                196.
                            },
                        32.,
                    ],
                    TextEdit::singleline(&mut self.search)
                        .id(Id::new("archive-search"))
                        .hint_text("Поиск по имени или пути")
                        .margin(7),
                )
                .changed()
            {
                let term = self.search.to_lowercase();
                self.matches = (!term.is_empty()).then(|| {
                    self.rows
                        .iter()
                        .enumerate()
                        .filter(|(_, row)| row.name.to_lowercase().contains(&term))
                        .map(|(i, _)| i)
                        .collect()
                });
            }
            label(
                ui,
                &format!(
                    "{}  ·  {}",
                    self.rows.len(),
                    self.total_size
                        .map(size)
                        .unwrap_or_else(|| "размер неизвестен".into())
                ),
            );
        });
        ui.separator();
        let count = self.matches.as_ref().map_or(self.rows.len(), Vec::len);
        if count == 0 && self.archive_ready {
            label(
                ui,
                if self.rows.is_empty() {
                    "В архиве нет файлов"
                } else {
                    "Совпадений нет"
                },
            );
        }
        let mut pick = None;
        ScrollArea::vertical()
            .id_salt("files")
            .show_rows(ui, 32., count, |ui, range| {
                for n in range {
                    let i = self.matches.as_ref().map_or(n, |hits| hits[n]);
                    let e = &self.rows[i];
                    let text = RichText::new(&e.name).color(if e.dir { HONEY } else { INK });
                    ui.horizontal(|ui| {
                        let res = ui.add_sized(
                            [ui.available_width() - 116., 31.],
                            Button::selectable(self.selected == Some(i), text).truncate(),
                        );
                        if res.clicked() {
                            pick = Some(i)
                        }
                        res.on_hover_text(&e.name);
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            label(
                                ui,
                                &if e.dir {
                                    "Папка".into()
                                } else {
                                    e.size.map(size).unwrap_or_else(|| "—".into())
                                },
                            );
                        });
                    });
                }
            });
        if let Some(i) = pick {
            self.show_file(ui.ctx(), i)
        }
    }
    fn read_options(&mut self, ui: &mut Ui) {
        title(ui, "Предпросмотр");
        let Some(path) = self.archive.clone() else {
            label(ui, "Выберите архив слева");
            return;
        };
        ui.horizontal(|ui| {
            let r = password_field(
                ui,
                READ_KEY,
                &mut self.read_password,
                ui.available_width() - 105.,
                "Пароль архива",
            );
            if action(ui, "Открыть", 94., false)
                || (r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)))
            {
                self.open(ui.ctx(), path.clone())
            }
        });
        ui.separator();
        let height = (ui.available_height() - 135.).max(95.);
        ui.allocate_ui(vec2(ui.available_width(), height), |ui| {
            match &self.preview {
                Some(Preview::Picture(im)) => {
                    ui.add(Image::new(im).max_size(vec2(ui.available_width(), height)).shrink_to_fit());
                }
                Some(Preview::Text(t)) => {
                    ScrollArea::vertical().max_height(height).show(ui, |ui| {
                        ui.add(Label::new(RichText::new(t).monospace().size(13.)).wrap());
                    });
                }
                None => {
                    if self.large_tar && self.job.is_none() && !self.archive_ready {
                        label(ui, "Быстрое чтение ограничено 8 ГиБ и 120 секундами. Продолжайте только для доверенных файлов. Полное чтение может занять много времени.");
                        if ui.button("Прочитать весь список TAR").clicked() {
                            self.large_tar = false;
                            let archive = path.clone();
                            self.start(ui.ctx(), "Читаю весь список TAR", move |p| {
                                Ok(Output::List(core::inspect_large_tar(&archive, p)?))
                            });
                        }
                        return;
                    }
                    let help = if !self.archive_ready && self.job.is_none() {
                        "Архив не открыт. Проверьте файл и пароль, затем нажмите «Открыть»."
                    } else if self.selected.is_some_and(|i| self.rows[i].dir) {
                        "Выбрана папка"
                    } else if self.selected.is_some() && self.job.is_some() {
                        "Загружаю предпросмотр…"
                    } else if self.selected.is_some() {
                        "Файл больше 8 МиБ или недоступен для просмотра"
                    } else {
                        "Выберите файл слева. Текст и изображения до 8 МиБ можно посмотреть без извлечения на диск."
                    };
                    label(ui, help);
                }
            }
        });
        ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
            if !self.archive_ready {
                ui.disable();
            }
            if action(ui, "Извлечь всё в папку…", ui.available_width(), true) {
                self.unpack(ui.ctx(), false, false)
            }
            ui.add_enabled_ui(self.selected.is_some_and(|i| !self.rows[i].dir), |ui| {
                if action(ui, "Извлечь выбранный файл…", ui.available_width(), false)
                {
                    self.unpack(ui.ctx(), true, false)
                }
            });
            if action(ui, "Проверить архив", ui.available_width(), false) {
                let pw = self.read_password.clone();
                self.start(ui.ctx(), "Проверяю архив", move |p| {
                    core::verify(&path, &pw, p)?;
                    Ok(Output::Info("Проверка завершена без ошибок".into()))
                })
            }
        });
    }
    fn bottom(&mut self, ui: &mut Ui) {
        if let Some(job) = &self.job {
            let done = job.p.done.load(Relaxed);
            let total = job.p.total.load(Relaxed);
            let elapsed = job.start.elapsed().as_secs_f32();
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(job.label);
                label(ui, &format!("{}   ·   {elapsed:.1} с", size(done)));
                if total > 0 {
                    ui.add(
                        ProgressBar::new((done as f32 / total as f32).min(1.))
                            .desired_width(ui.available_width() - 125.)
                            .show_percentage(),
                    );
                }
                if ui.button("Отмена").clicked() {
                    job.p.cancelled.store(true, Relaxed)
                }
            });
        } else {
            ui.horizontal(|ui| {
                let w = ui.available_width() - if self.created.is_some() { 315. } else { 158. };
                ui.add_sized(
                    [w, 30.],
                    Label::new(RichText::new(&self.message).color(if self.error {
                        BAD
                    } else {
                        MUTED
                    }))
                    .truncate()
                    .halign(Align::Min),
                )
                .on_hover_text(&self.message);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if let Some(dir) = &self.result {
                        if ui.button("Открыть папку").clicked()
                            && let Err(e) = shell::folder(dir)
                        {
                            self.error = true;
                            self.message = e.to_string()
                        }
                        if let Some(path) = self.created.clone()
                            && ui.button("Открыть архив").clicked()
                        {
                            forget_field(ui.ctx(), READ_KEY, &mut self.read_password);
                            self.open(ui.ctx(), path);
                        }
                    } else {
                        label(ui, &format!("VSEM   /   v{}", env!("CARGO_PKG_VERSION")));
                    }
                });
            });
        }
    }
    pub fn draw(&mut self, ctx: &eg::Context) {
        self.finish(ctx);
        let busy = self.job.is_some();
        if !busy {
            let files: Vec<_> = ctx.input(|i| {
                i.raw
                    .dropped_files
                    .iter()
                    .filter_map(|f| f.path.clone())
                    .collect()
            });
            if files.len() == 1
                && Format::detect(&files[0]).is_ok()
                && (!self.pack || self.inputs.is_empty())
                && files[0].is_file()
            {
                self.pending_extract = false;
                self.open(ctx, files[0].clone())
            } else if !files.is_empty() {
                self.add(ctx, files)
            }
            if self.job.is_none() && open_shortcut(ctx) {
                self.choose(ctx)
            }
        }
        if ctx.input(|i| i.viewport().close_requested())
            && let Some(job) = &self.job
        {
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            job.p.cancelled.store(true, Relaxed);
        }
        let busy = self.job.is_some();
        TopBottomPanel::top("top")
            .frame(
                Frame::new()
                    .inner_margin(Margin::symmetric(24, 16))
                    .fill(BG),
            )
            .show(ctx, |ui| {
                ui.add_enabled_ui(!busy, |ui| self.top(ui));
            });
        TopBottomPanel::bottom("bottom")
            .frame(
                Frame::new()
                    .inner_margin(Margin::symmetric(24, 12))
                    .fill(BG),
            )
            .show(ctx, |ui| self.bottom(ui));
        CentralPanel::default()
            .frame(Frame::new().inner_margin(Margin::symmetric(22, 4)).fill(BG))
            .show(ctx, |ui| {
                if busy {
                    ui.disable()
                }
                let r = ui.available_rect_before_wrap();
                let w = (r.width() * 0.36).clamp(345., 420.);
                let left = Rect::from_min_max(r.min, pos2(r.max.x - w - 16., r.max.y));
                let right = Rect::from_min_max(pos2(r.max.x - w, r.min.y), r.max);
                ui.scope_builder(UiBuilder::new().max_rect(left), |ui| {
                    panel().show(ui, |ui| {
                        ui.set_min_size(ui.available_size());
                        if self.pack {
                            self.inputs_ui(ui)
                        } else {
                            self.browse(ui)
                        }
                    });
                });
                ui.scope_builder(UiBuilder::new().max_rect(right), |ui| {
                    panel().stroke(Stroke::new(1., LINE)).show(ui, |ui| {
                        ui.set_min_size(ui.available_size());
                        if self.pack {
                            self.options(ui)
                        } else {
                            self.read_options(ui)
                        }
                    });
                });
            });
        if self.help {
            Window::new("Настройки").open(&mut self.help).collapsible(false).resizable(false).default_width(380.).show(ctx,|ui|{
                ui.label("VSEM WinRAR   /   Независимый архиватор");
                label(ui,&format!("Рабочих потоков до {}. Все операции выполняются локально.",Progress::threads()));
                ui.separator();label(ui,"Авто выбирает 7z с паролем, TAR.ZST для папок и больших несжатых файлов, ZIP для остальных. Уже сжатые файлы в ZIP хранятся без повторного сжатия.");
                ui.separator();
                ui.label("Масштаб интерфейса");
                let mut zoom=ctx.zoom_factor();
                if ui.add(Slider::new(&mut zoom,0.8..=1.2).step_by(0.05)).changed(){ctx.set_zoom_factor(zoom)}
                #[cfg(windows)] {
                    ui.separator();label(ui,"Меню Проводника для текущего пользователя. В Windows 11 откройте «Показать дополнительные параметры».");
                    for (title,state) in [("Добавить пункты",true),("Убрать пункты",false)]{
                        if ui.button(title).clicked(){
                            match shell::menu(state){
                                Ok(())=>{self.error=false;self.message="Меню Проводника обновлено".into()},
                                Err(e)=>{self.error=true;self.message=e.to_string()}
                            }
                        }
                    }
                }
            });
        }
    }
}
impl eframe::App for App {
    fn update(&mut self, ctx: &eg::Context, _: &mut eframe::Frame) {
        self.draw(ctx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn render(ctx: &eg::Context, app: &mut App, w: f32, h: f32) -> FullOutput {
        let raw = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(w, h))),
            ..Default::default()
        };
        ctx.run(raw, |c| app.draw(c))
    }
    #[test]
    fn desktop_frames_and_preview() {
        let ctx = eg::Context::default();
        let mut app = App::new(&ctx, vec![]);
        for (w, h) in [(880., 610.), (1080., 710.), (1400., 800.)] {
            let out = render(&ctx, &mut app, w, h);
            assert!(!out.shapes.is_empty());
            assert!(app.pack);
        }
        app.open(&ctx, "tests/hello.rar".into());
        settle(&ctx, &mut app);
        assert!(!app.error, "{}", app.message);
        assert!(!app.pack);
        assert_eq!(app.rows.len(), 1);
        app.show_file(&ctx, 0);
        settle(&ctx, &mut app);
        assert!(matches!(app.preview,Some(Preview::Text(ref s)) if s=="VSEM archive test\n"));
    }
    fn settle(ctx: &eg::Context, app: &mut App) {
        let start = Instant::now();
        while app.job.is_some() {
            std::thread::sleep(Duration::from_millis(5));
            render(ctx, app, 880., 610.);
            assert!(start.elapsed().as_secs() < 20, "{}", app.message);
        }
    }

    fn drop_files(ctx: &eg::Context, app: &mut App, paths: &[PathBuf]) {
        let raw = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(880., 610.))),
            dropped_files: paths
                .iter()
                .map(|path| eg::DroppedFile {
                    path: Some(path.clone()),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        let _ = ctx.run(raw, |c| app.draw(c));
        settle(ctx, app);
        assert!(!app.error, "{}", app.message);
    }

    #[test]
    fn open_shortcut_uses_modifiers_at_key_down() {
        for modifiers in [Modifiers::COMMAND, Modifiers::NONE] {
            let ctx = eg::Context::default();
            let input = RawInput {
                modifiers: Modifiers::NONE,
                events: vec![Event::Key {
                    key: Key::O,
                    physical_key: Some(Key::O),
                    pressed: true,
                    repeat: false,
                    modifiers,
                }],
                ..Default::default()
            };
            let _ = ctx.run(input, |ctx| {
                assert_eq!(open_shortcut(ctx), modifiers.command);
                assert!(!open_shortcut(ctx));
            });
        }
    }

    #[test]
    fn dropped_inputs_and_picture_preview() -> Result<()> {
        let t = tempfile::tempdir()?;
        let image = t.path().join("Картинка.png");
        std::fs::copy("assets/app.png", &image)?;
        let ctx = eg::Context::default();
        let mut app = App::new(&ctx, vec![]);
        drop_files(&ctx, &mut app, &[image.clone(), image.clone()]);
        assert_eq!(app.inputs.len(), 1);
        assert_eq!(app.resolved(), Format::Zip);
        drop_files(&ctx, &mut app, &[t.path().to_path_buf()]);
        assert_eq!(app.inputs.len(), 2);
        assert_eq!(app.resolved(), Format::Tzst);
        app.password.push_str("test");
        assert_eq!(app.resolved(), Format::Seven);
        app.inputs.clear();
        let path = t.path().join("Мой архив.zip");
        core::create(&[image], &path, Format::Zip, 1, "", &Progress::default())?;
        drop_files(&ctx, &mut app, &[path]);
        assert!(app.archive_ready && !app.pack);
        assert_eq!(app.rows[0].name, "Картинка.png");
        app.show_file(&ctx, 0);
        settle(&ctx, &mut app);
        assert!(matches!(app.preview, Some(Preview::Picture(_))));
        Ok(())
    }

    #[test]
    fn failed_open_clears_pending_extraction_and_allows_retry() -> Result<()> {
        let t = tempfile::tempdir()?;
        let path = t.path().join("data.tar");
        std::fs::write(&path, [])?;
        let ctx = eg::Context::default();
        let mut app = App::new(
            &ctx,
            vec!["--extract".into(), path.clone().into_os_string()],
        );
        settle(&ctx, &mut app);
        assert!(app.error && !app.archive_ready && !app.pending_extract);
        assert!(!t.path().join("data").exists());
        std::fs::write(&path, [0; 1024])?;
        app.open(&ctx, path);
        settle(&ctx, &mut app);
        assert!(app.archive_ready && !app.error);
        assert!(!t.path().join("data").exists());
        Ok(())
    }

    #[test]
    fn cancelled_job_resets_ui_and_does_not_start_extraction() {
        let ctx = eg::Context::default();
        let mut app = App::new(&ctx, vec![]);
        app.pending_extract = true;
        app.start(&ctx, "Тест", |p| {
            p.cancelled.store(true, Relaxed);
            p.check()?;
            unreachable!()
        });
        settle(&ctx, &mut app);
        assert!(!app.error && !app.pending_extract);
        assert_eq!(app.message, "Операция отменена");
    }

    #[test]
    fn new_folder_does_not_replace_an_existing_one() {
        let t = tempfile::tempdir().unwrap();
        let src = Path::new("source.tar.gz");
        std::fs::create_dir(t.path().join("source")).unwrap();
        assert_eq!(target(t.path(), src), t.path().join("source (2)"));
        assert_eq!(stem(Path::new("source.TAR.ZSTD")), "source");
        assert_eq!(stem(Path::new("notes.txt.zstd")), "notes.txt");
    }

    #[test]
    fn creation_resets_password_and_editor_history() {
        let ctx = eg::Context::default();
        let mut app = App::new(&ctx, vec![]);
        app.password.push_str("fixture-only");
        assert_eq!(app.resolved(), Format::Seven);
        render(&ctx, &mut app, 880., 610.);
        assert_no_history(&ctx, WRITE_KEY);
        app.start(&ctx, "Готово", |_| {
            Ok(Output::Saved(PathBuf::from("example.7z"), true))
        });
        settle(&ctx, &mut app);
        assert!(!app.error && app.created.is_some());
        assert!(app.password.is_empty());
        assert_no_history(&ctx, WRITE_KEY);
    }

    fn assert_no_history(ctx: &eg::Context, key: &str) {
        let undo = TextEdit::load_state(ctx, Id::new(key)).unwrap().undoer();
        let blank = (Default::default(), String::new());
        assert!(!undo.has_undo(&blank) && !undo.has_redo(&blank) && !undo.is_in_flux());
    }

    #[test]
    fn switching_and_closing_clear_the_read_session() {
        let ctx = eg::Context::default();
        let mut app = App::new(&ctx, vec![]);
        app.open(&ctx, "tests/hello.rar".into());
        settle(&ctx, &mut app);
        assert!(app.archive_ready);
        for switching in [true, false] {
            app.read_password.push_str("fixture-only");
            app.selected = Some(0);
            app.preview = Some(Preview::Text("sample".into()));
            app.search.push_str("old");
            render(&ctx, &mut app, 880., 610.);
            assert_no_history(&ctx, READ_KEY);
            if switching {
                app.open(&ctx, "tests/compressed.rar".into());
            } else {
                app.close_archive(&ctx);
                assert!(app.archive.is_none() && !app.pending_extract);
            }
            assert!(app.read_password.is_empty() && !app.archive_ready);
            assert!(app.selected.is_none() && app.preview.is_none());
            assert!(app.rows.is_empty() && app.search.is_empty());
            assert_no_history(&ctx, READ_KEY);
            settle(&ctx, &mut app);
            assert_eq!(app.archive_ready, switching);
            assert!(!app.error && !app.message.contains("fixture-only"));
        }
    }

    #[test]
    fn cancelled_list_does_not_trigger_pending_extraction() {
        let ctx = eg::Context::default();
        let mut app = App::new(&ctx, vec![]);
        let t = tempfile::tempdir().unwrap();
        app.archive = Some(t.path().join("sample.zip"));
        app.pending_extract = true;
        app.start(&ctx, "Тест", |p| {
            p.cancelled.store(true, Relaxed);
            Ok(Output::List(Vec::new()))
        });
        settle(&ctx, &mut app);
        assert!(!app.archive_ready && !app.pending_extract && !app.error && app.result.is_none());
        assert_eq!(std::fs::read_dir(t.path()).unwrap().count(), 0);
    }

    #[test]
    fn unknown_stream_size_is_not_zero() {
        let ctx = eg::Context::default();
        let mut app = App::new(&ctx, vec![]);
        app.start(&ctx, "Тест", |_| {
            Ok(Output::List(vec![Entry {
                name: "stream".into(),
                size: None,
                dir: false,
            }]))
        });
        settle(&ctx, &mut app);
        assert!(app.archive_ready && app.total_size.is_none());
    }
}
