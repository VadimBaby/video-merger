#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use eframe::egui;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::thread;

const MAX_VIDEOS: usize = 10;
const AUDIO_EXT: [&str; 6] = ["mp3", "m4a", "aac", "wav", "flac", "ogg"];
/// Название, описание, бит на пиксель
const LEVELS: [(&str, &str, f64); 4] = [
    ("Максимальное качество", "Почти без заметных потерь, самый большой файл", 0.20),
    ("Высокое", "Отлично для YouTube и архива", 0.13),
    ("Среднее", "Хорошо для соцсетей и мессенджеров", 0.08),
    ("Сильное сжатие", "Маленький файл, в движении заметны артефакты", 0.04),
];
const CUSTOM: usize = LEVELS.len();

/// Windows: FFmpeg зашит внутрь exe и при первом запуске распаковывается во временную папку.
#[cfg(all(windows, feature = "embed"))]
fn tool() -> PathBuf {
    static BYTES: &[u8] = include_bytes!("../bin/ffmpeg.exe");
    let dir = std::env::temp_dir().join("video_merger-ffmpeg-6.1.1");
    let exe = dir.join("ffmpeg.exe");
    let ready = std::fs::metadata(&exe).is_ok_and(|m| m.len() == BYTES.len() as u64);
    if !ready {
        let part = dir.join("ffmpeg.part");
        let _ = std::fs::create_dir_all(&dir)
            .and_then(|_| std::fs::write(&part, BYTES))
            .and_then(|_| std::fs::rename(&part, &exe));
    }
    exe
}

/// Mac: FFmpeg лежит внутри .app рядом с программой.
/// Остальные пути нужны только при запуске через cargo run.
#[cfg(not(all(windows, feature = "embed")))]
fn tool() -> PathBuf {
    let file = format!("ffmpeg{}", std::env::consts::EXE_SUFFIX);
    let near = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    near.into_iter()
        .chain([PathBuf::from("/opt/homebrew/bin"), PathBuf::from("/usr/local/bin")])
        .map(|dir| dir.join(&file))
        .find(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from(file))
}

fn command() -> Command {
    #[allow(unused_mut)]
    let mut cmd = Command::new(tool());
    // Чтобы на Windows не мелькало окно консоли
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    cmd
}

/// Возвращает длительность в секундах и наличие звука (по выводу `ffmpeg -i`).
fn probe(path: &Path) -> Result<(f64, bool), String> {
    let out = command()
        .arg("-hide_banner")
        .arg("-i")
        .arg(path)
        .output()
        .map_err(|e| format!("Не удалось запустить FFmpeg: {e}"))?;
    let info = String::from_utf8_lossy(&out.stderr);
    let duration = info
        .lines()
        .find_map(|l| l.trim().strip_prefix("Duration: "))
        .and_then(|l| l.split(',').next())
        .and_then(|time| {
            time.split(':')
                .try_fold(0.0, |acc, part| part.parse::<f64>().ok().map(|v| acc * 60.0 + v))
        })
        .ok_or_else(|| format!("Не удалось прочитать файл {}", path.display()))?;
    let has_audio = info
        .lines()
        .any(|l| l.trim().starts_with("Stream #") && l.contains("Audio:"));
    Ok((duration, has_audio))
}

#[derive(Clone)]
struct Clip {
    id: u64,
    path: PathBuf,
    duration: f64,
    sound: bool,
}

#[derive(Clone)]
struct Settings {
    through_black: bool,
    transition: f64,
    fade: f64,
    short_side: u32,
    vertical: bool,
    fps: u32,
    level: usize,
    custom_mbps: f64,
    music: Option<PathBuf>,
}

impl Settings {
    fn size(&self) -> (u32, u32) {
        let long = self.short_side * 16 / 9;
        if self.vertical { (self.short_side, long) } else { (long, self.short_side) }
    }

    /// Битрейт видео в Мбит/с
    fn mbps(&self) -> f64 {
        if self.level == CUSTOM {
            return self.custom_mbps;
        }
        let (w, h) = self.size();
        f64::from(w * h * self.fps) * LEVELS[self.level].2 / 1e6
    }
}

enum Msg {
    Progress(f32),
    Done(Result<PathBuf, String>),
}

fn merge(
    files: &[Clip],
    output: &Path,
    s: &Settings,
    tx: &Sender<Msg>,
    ctx: &egui::Context,
) -> Result<(), String> {
    if files.iter().map(|c| &c.path).chain(s.music.as_ref()).any(|f| f == output) {
        return Err("Нельзя сохранять результат поверх исходного видео".into());
    }

    let n = files.len();
    let t = s.transition;
    let (w, h) = s.size();
    let fps = f64::from(s.fps);
    let mut cmd = command();
    cmd.args(["-y", "-v", "error", "-nostats", "-progress", "pipe:1"]);

    let mut filters = Vec::new();
    let mut durations = Vec::new();

    for (i, clip) in files.iter().enumerate() {
        let file = &clip.path;
        let (raw, has_audio) = probe(file)?;
        // Длительность, кратная кадру, чтобы переходы не "уплывали"
        let d = (raw * fps).floor() / fps;
        if d <= 0.0 || (n > 1 && d <= 2.0 * t) {
            return Err(format!(
                "Видео слишком короткое для такого перехода: {}",
                file.display()
            ));
        }
        durations.push(d);
        cmd.arg("-i").arg(file);

        filters.push(format!(
            "[{i}:v:0]scale={w}:{h}:force_original_aspect_ratio=decrease,\
             pad={w}:{h}:(ow-iw)/2:(oh-ih)/2,setsar=1,fps={fps},format=yuv420p,\
             tpad=stop_mode=clone:stop_duration=1,trim=duration={d:.6},\
             setpts=PTS-STARTPTS,settb=AVTB[v{i}]"
        ));

        // Если звука нет, подставляем тишину
        let source = if has_audio && clip.sound {
            format!("[{i}:a:0]aresample=48000,")
        } else {
            "anullsrc=r=48000:cl=stereo,".to_string()
        };
        filters.push(format!(
            "{source}aformat=sample_rates=48000:channel_layouts=stereo,\
             apad,atrim=duration={d:.6},asetpts=PTS-STARTPTS[a{i}]"
        ));
    }

    // Цепочка переходов: каждый следующий клип накладывается на конец предыдущих
    let (mut video, mut audio) = ("v0".to_string(), "a0".to_string());
    let mut total = durations[0];
    let kind = if s.through_black { "fadeblack" } else { "fade" };
    for i in 1..n {
        let offset = total - t;
        filters.push(format!(
            "[{video}][v{i}]xfade=transition={kind}:duration={t:.3}:offset={offset:.6}[vx{i}]"
        ));
        filters.push(format!("[{audio}][a{i}]acrossfade=d={t:.3}:c1=qsin:c2=qsin[ax{i}]"));
        video = format!("vx{i}");
        audio = format!("ax{i}");
        total += durations[i] - t;
    }

    // Музыка повторяется, если она короче видео, и обрезается по его концу
    if let Some(music) = &s.music {
        cmd.args(["-stream_loop", "-1"]).arg("-i").arg(music);
        filters.push(format!(
            "[{n}:a:0]aresample=48000,aformat=sample_rates=48000:channel_layouts=stereo,\
             atrim=duration={total:.6},asetpts=PTS-STARTPTS[music]"
        ));
        filters.push(format!(
            "[{audio}][music]amix=inputs=2:duration=first:normalize=0,\
             alimiter=limit=0.95:level=false[mix]"
        ));
        audio = "mix".to_string();
    }

    // Затухание картинки и звука в конце
    let fade = s.fade.min(total);
    let start = total - fade;
    filters.push(format!("[{video}]fade=t=out:st={start:.6}:d={fade:.3}[vout]"));
    filters.push(format!("[{audio}]afade=t=out:st={start:.6}:d={fade:.3}[aout]"));

    let mut child = cmd
        .arg("-filter_complex")
        .arg(filters.join(";"))
        .args(["-map", "[vout]", "-map", "[aout]"])
        .args(["-c:v", "libx264", "-preset", "medium", "-b:v"])
        .arg(format!("{:.0}k", s.mbps() * 1000.0))
        .arg("-maxrate")
        .arg(format!("{:.0}k", s.mbps() * 1500.0))
        .arg("-bufsize")
        .arg(format!("{:.0}k", s.mbps() * 2000.0))
        .args(["-c:a", "aac", "-b:a", "192k", "-movflags", "+faststart"])
        .arg(output)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Не удалось запустить ffmpeg: {e}"))?;

    // Ошибки читаем в отдельном потоке, чтобы ffmpeg не завис на полном буфере
    let mut stderr = child.stderr.take().ok_or("Нет stderr")?;
    let errors = thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stderr.read_to_end(&mut buf);
        String::from_utf8_lossy(&buf).into_owned()
    });

    let stdout = child.stdout.take().ok_or("Нет stdout")?;
    for line in BufReader::new(stdout).lines().map_while(Result::ok) {
        if let Some(us) = line.strip_prefix("out_time_us=") {
            if let Ok(us) = us.parse::<f64>() {
                let _ = tx.send(Msg::Progress((us / 1e6 / total).clamp(0.0, 1.0) as f32));
                ctx.request_repaint();
            }
        }
    }

    let status = child.wait().map_err(|e| e.to_string())?;
    let log = errors.join().unwrap_or_default();
    if status.success() {
        Ok(())
    } else {
        Err(format!("Ошибка FFmpeg:\n{log}"))
    }
}

struct App {
    files: Vec<Clip>,
    next_id: u64,
    result: Option<PathBuf>,
    settings: Settings,
    progress: f32,
    status: String,
    job: Option<Receiver<Msg>>,
}

impl Default for App {
    fn default() -> Self {
        Self {
            files: Vec::new(),
            next_id: 0,
            result: None,
            settings: Settings {
                through_black: false,
                transition: 1.0,
                fade: 2.0,
                short_side: 1080,
                vertical: false,
                fps: 30,
                level: 1,
                custom_mbps: 8.0,
                music: None,
            },
            progress: 0.0,
            status: String::new(),
            job: None,
        }
    }
}

const EXTENSIONS: [&str; 6] = ["mp4", "mov", "m4v", "mkv", "avi", "webm"];
const ACCENT: egui::Color32 = egui::Color32::from_rgb(110, 118, 255);
const CARD: egui::Color32 = egui::Color32::from_rgb(30, 31, 38);
const MUTED: egui::Color32 = egui::Color32::from_rgb(140, 143, 158);

fn setup_style(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Dark);
    ctx.all_styles_mut(|style| {
        style.spacing.item_spacing = egui::vec2(8.0, 10.0);
        style.spacing.button_padding = egui::vec2(10.0, 5.0);
        style.spacing.slider_width = 220.0;
        let v = &mut style.visuals;
        v.panel_fill = egui::Color32::from_rgb(19, 20, 25);
        v.selection.bg_fill = ACCENT;
        v.selection.stroke.color = egui::Color32::WHITE;
        for w in [&mut v.widgets.inactive, &mut v.widgets.hovered, &mut v.widgets.active] {
            w.rounding = egui::Rounding::same(8.0);
        }
    });
}

impl App {
    fn add(&mut self, paths: impl IntoIterator<Item = PathBuf>) {
        for path in paths {
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or_default()
                .to_lowercase();
            if AUDIO_EXT.contains(&ext.as_str()) {
                self.settings.music = Some(path);
            } else if !EXTENSIONS.contains(&ext.as_str()) {
                self.status = "Этот файл не похож на видео или музыку".into();
            } else if self.files.len() >= MAX_VIDEOS {
                self.status = format!("Можно добавить не больше {MAX_VIDEOS} видео");
            } else {
                match probe(&path) {
                    Ok((duration, _)) => {
                        self.next_id += 1;
                        let id = self.next_id;
                        self.files.push(Clip { id, path, duration, sound: true });
                        self.status.clear();
                    }
                    Err(e) => self.status = e,
                }
            }
        }
    }

    /// Примерные длительность (с) и размер (МБ) результата
    fn estimate(&self) -> (f64, f64) {
        let s = &self.settings;
        let sum: f64 = self.files.iter().map(|c| c.duration).sum();
        let overlap = self.files.len().saturating_sub(1) as f64 * s.transition;
        let total = (sum - overlap).max(0.0);
        (total, (s.mbps() * 1e6 + 192_000.0) * total / 8.0 / 1e6)
    }

    fn start(&mut self, ctx: &egui::Context) {
        let Some(mut output) = rfd::FileDialog::new()
            .add_filter("MP4", &["mp4"])
            .set_file_name("result.mp4")
            .save_file()
        else {
            return;
        };
        output.set_extension("mp4");

        let (tx, rx) = channel();
        let (files, settings, ctx) = (self.files.clone(), self.settings.clone(), ctx.clone());
        self.job = Some(rx);
        self.result = None;
        self.progress = 0.0;
        self.status = "Склеиваю...".into();
        thread::spawn(move || {
            let result = merge(&files, &output, &settings, &tx, &ctx).map(|_| output);
            let _ = tx.send(Msg::Done(result));
            ctx.request_repaint();
        });
    }

    /// Большая область: сюда перетаскивают файлы, по клику открывается выбор.
    fn drop_zone(&mut self, ui: &mut egui::Ui) {
        let height = if self.files.is_empty() { 220.0 } else { 90.0 };
        let size = egui::vec2(ui.available_width(), height);
        let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
        let dragging = ui.ctx().input(|i| !i.raw.hovered_files.is_empty());
        let active = dragging || response.hovered();

        let fill = if dragging { ACCENT.gamma_multiply(0.2) } else { CARD };
        let border = if active { ACCENT } else { MUTED.gamma_multiply(0.4) };
        ui.painter()
            .rect(rect, 14.0, fill, egui::Stroke::new(1.5, border));
        let title = if dragging { "Отпустите, чтобы добавить" } else { "Перетащите видео или музыку" };
        ui.painter().text(
            rect.center() - egui::vec2(0.0, 11.0),
            egui::Align2::CENTER_CENTER,
            title,
            egui::FontId::proportional(18.0),
            egui::Color32::WHITE,
        );
        ui.painter().text(
            rect.center() + egui::vec2(0.0, 14.0),
            egui::Align2::CENTER_CENTER,
            "или нажмите, чтобы выбрать",
            egui::FontId::proportional(13.0),
            MUTED,
        );

        if response.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
            if let Some(paths) = rfd::FileDialog::new()
                .add_filter("Видео", &EXTENSIONS)
                .pick_files()
            {
                self.add(paths);
            }
        }
    }

    fn file_list(&mut self, ui: &mut egui::Ui) {
        if self.files.is_empty() {
            return;
        }
        let any = self.files.iter().any(|c| c.sound);
        let text = if any { "Отключить звук везде" } else { "Включить звук везде" };
        if ui.button(text).clicked() {
            self.files.iter_mut().for_each(|c| c.sound = !any);
        }

        let (mut moved, mut remove) = (None, None);
        let count = self.files.len();
        for (i, clip) in self.files.iter_mut().enumerate() {
            let row = egui::Frame::none()
                .fill(CARD)
                .rounding(10.0)
                .inner_margin(10.0)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let (r, handle) =
                            ui.allocate_exact_size(egui::vec2(14.0, 18.0), egui::Sense::drag());
                        for dy in [-4.0, 0.0, 4.0] {
                            ui.painter().hline(r.x_range(), r.center().y + dy, (1.5, MUTED));
                        }
                        handle.dnd_set_drag_payload(i);
                        handle.on_hover_cursor(egui::CursorIcon::Grab);
                        ui.colored_label(ACCENT, format!("{:02}", i + 1));
                        if speaker(ui, clip.id, clip.sound).clicked() {
                            clip.sound = !clip.sound;
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button("×").clicked() {
                                remove = Some(i);
                            }
                            if ui.add_enabled(i + 1 < count, egui::Button::new("⏷").small()).clicked() {
                                moved = Some((i, i + 1));
                            }
                            if ui.add_enabled(i > 0, egui::Button::new("⏶").small()).clicked() {
                                moved = Some((i, i - 1));
                            }
                            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                                let name = clip.path.file_name().unwrap_or_default().to_string_lossy();
                                let label = egui::Label::new(name.as_ref())
                                    .truncate()
                                    .selectable(false)
                                    .sense(egui::Sense::drag());
                                ui.add(label).dnd_set_drag_payload(i);
                            });
                        });
                    });
                })
                .response;
            if row.dnd_hover_payload::<usize>().is_some() {
                ui.painter().rect_stroke(row.rect, 10.0, (2.0, ACCENT));
            }
            if let Some(from) = row.dnd_release_payload::<usize>() {
                moved = Some((*from, i));
            }
        }
        if let Some((from, to)) = moved {
            if from < count {
                let clip = self.files.remove(from);
                self.files.insert(to, clip);
            }
        }
        if let Some(i) = remove {
            self.files.remove(i);
        }
    }

    fn settings_panel(&mut self, ui: &mut egui::Ui) {
        let s = &mut self.settings;

        ui.label("Музыка");
        ui.horizontal(|ui| {
            if ui.button("♫ Добавить").clicked() {
                if let Some(path) = rfd::FileDialog::new()
                    .add_filter("Музыка", &AUDIO_EXT)
                    .pick_file()
                {
                    s.music = Some(path);
                }
            }
            if s.music.is_some() && ui.button("× Убрать").clicked() {
                s.music = None;
            }
        });
        if let Some(music) = &s.music {
            let name = music.file_name().unwrap_or_default().to_string_lossy();
            ui.add(egui::Label::new(name.as_ref()).truncate());
        }

        ui.label("Переход, с");
        ui.horizontal_wrapped(|ui| {
            chips(ui, &mut s.transition, &[(0.5, "0,5"), (1.0, "1"), (1.5, "1,5"), (2.0, "2")]);
            ui.add(number(&mut s.transition, 0.2, 3.0));
        });
        ui.horizontal_wrapped(|ui| {
            chips(ui, &mut s.through_black, &[(false, "Перекрёстный"), (true, "Через затемнение")]);
        });
        ui.label("Затухание в конце, с");
        ui.horizontal_wrapped(|ui| {
            chips(ui, &mut s.fade, &[(1.0, "1"), (2.0, "2"), (3.0, "3"), (5.0, "5")]);
            ui.add(number(&mut s.fade, 0.5, 5.0));
        });
        ui.label("Разрешение");
        ui.horizontal_wrapped(|ui| {
            chips(ui, &mut s.short_side, &[(720, "720p"), (1080, "1080p"), (1440, "2K"), (2160, "4K")]);
        });
        ui.label("Формат");
        ui.horizontal_wrapped(|ui| {
            chips(ui, &mut s.vertical, &[(false, "16:9"), (true, "9:16")]);
        });
        ui.label("Кадр/с");
        ui.horizontal_wrapped(|ui| {
            chips(ui, &mut s.fps, &[(24, "24"), (25, "25"), (30, "30"), (50, "50"), (60, "60")]);
        });
        ui.label("Сжатие");
        ui.horizontal_wrapped(|ui| {
            chips(
                ui,
                &mut s.level,
                &[(0, "Максимум"), (1, "Высокое"), (2, "Среднее"), (3, "Сильное"), (CUSTOM, "Своё")],
            );
        });
        let description = LEVELS.get(s.level).map_or("Свой битрейт", |l| l.1);
        ui.colored_label(MUTED, description);
        let mut value = s.mbps();
        if ui.add(number(&mut value, 0.5, 200.0).suffix(" Мбит/с")).changed() {
            s.custom_mbps = value;
            s.level = CUSTOM;
        }
    }
}

fn mix(a: egui::Color32, b: egui::Color32, t: f32) -> egui::Color32 {
    let f = |x: u8, y: u8| (f32::from(x) + (f32::from(y) - f32::from(x)) * t) as u8;
    egui::Color32::from_rgb(f(a.r(), b.r()), f(a.g(), b.g()), f(a.b(), b.b()))
}

/// Горизонтальный ряд кнопок-блоков с плавной подсветкой выбранной
fn chips<T: PartialEq + Copy>(ui: &mut egui::Ui, value: &mut T, options: &[(T, &str)]) {
    for &(option, text) in options {
        let font = egui::FontId::proportional(14.0);
        let galley = ui
            .painter()
            .layout_no_wrap(text.to_string(), font, egui::Color32::PLACEHOLDER);
        let size = galley.size() + egui::vec2(24.0, 14.0);
        let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
        if response.clicked() {
            *value = option;
        }
        let t = ui.ctx().animate_bool_with_time(response.id, *value == option, 0.2);
        let base = if response.hovered() { mix(CARD, ACCENT, 0.15) } else { CARD };
        let fill = mix(base, ACCENT, t * 0.45);
        let border = mix(CARD, ACCENT, t);
        ui.painter().rect(rect, 9.0, fill, egui::Stroke::new(1.5, border));
        let color = mix(MUTED, egui::Color32::WHITE, t);
        ui.painter()
            .galley(rect.center() - galley.size() / 2.0, galley, color);
        response.on_hover_cursor(egui::CursorIcon::PointingHand);
    }
}

/// Значок динамика: зелёный — звук есть, красный перечёркнутый — выключен
fn speaker(ui: &mut egui::Ui, id: u64, on: bool) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(22.0, 18.0), egui::Sense::click());
    let t = ui
        .ctx()
        .animate_bool_with_time(egui::Id::new(("sound", id)), on, 0.25);
    let color = mix(
        egui::Color32::from_rgb(235, 87, 87),
        egui::Color32::from_rgb(76, 201, 120),
        t,
    );
    let at = |x: f32, y: f32| rect.min + egui::vec2(x, y);
    let painter = ui.painter();
    painter.rect_filled(egui::Rect::from_min_max(at(2.0, 6.0), at(6.0, 12.0)), 0.0, color);
    painter.add(egui::Shape::convex_polygon(
        vec![at(6.0, 6.0), at(11.0, 2.0), at(11.0, 16.0), at(6.0, 12.0)],
        color,
        egui::Stroke::NONE,
    ));
    let waves = egui::Stroke::new(1.5, color.gamma_multiply(t));
    painter.add(egui::Shape::line(vec![at(14.0, 6.0), at(15.5, 9.0), at(14.0, 12.0)], waves));
    painter.add(egui::Shape::line(vec![at(17.0, 3.0), at(20.0, 9.0), at(17.0, 15.0)], waves));
    // Перечёркивающая линия "вырастает" при выключении
    if t < 1.0 {
        let end = at(2.0, 2.0) + egui::vec2(18.0, 14.0) * (1.0 - t);
        painter.line_segment([at(2.0, 2.0), end], (2.0, color));
    }
    response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text(if on { "Выключить звук" } else { "Включить звук" })
}

/// Открывает Проводник или Finder с выделенным файлом
fn reveal(path: &Path) -> std::io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        Command::new("explorer")
            .raw_arg(format!("/select,\"{}\"", path.display()))
            .spawn()?;
    }
    #[cfg(target_os = "macos")]
    Command::new("open").arg("-R").arg(path).spawn()?;
    #[cfg(not(any(windows, target_os = "macos")))]
    Command::new("xdg-open").arg(path.parent().unwrap_or(path)).spawn()?;
    Ok(())
}

/// Числовое поле: щёлкните и введите значение с клавиатуры
fn number(value: &mut f64, min: f64, max: f64) -> egui::DragValue<'_> {
    egui::DragValue::new(value)
        .range(min..=max)
        .speed(0.1)
        .max_decimals(1)
        .custom_parser(|text| text.trim().replace(',', ".").parse().ok())
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Some(msg) = self.job.as_ref().and_then(|rx| rx.try_recv().ok()) {
            match msg {
                Msg::Progress(p) => self.progress = p,
                Msg::Done(result) => {
                    self.job = None;
                    self.status = match result {
                        Ok(path) => {
                            let text = format!("Готово: {}", path.display());
                            self.result = Some(path);
                            text
                        }
                        Err(e) => e,
                    };
                }
            }
        }
        let idle = self.job.is_none();

        if idle {
            let dropped = ctx.input(|i| i.raw.dropped_files.clone());
            self.add(dropped.into_iter().filter_map(|f| f.path));
        }

        let frame = egui::Frame::central_panel(&ctx.style()).inner_margin(24.0);
        egui::CentralPanel::default().frame(frame).show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.heading("Склейка видео");
                ui.colored_label(MUTED, format!("{} из {MAX_VIDEOS}", self.files.len()));

                ui.add_enabled_ui(idle, |ui| {
                    self.drop_zone(ui);
                    self.file_list(ui);
                    self.settings_panel(ui);
                });

                if !self.files.is_empty() {
                    let (seconds, mb) = self.estimate();
                    let seconds = seconds.round() as u64;
                    ui.label(format!(
                        "Длина {}:{:02}, размер примерно {:.0} МБ",
                        seconds / 60,
                        seconds % 60,
                        mb
                    ));
                }
                let ready = idle && !self.files.is_empty();
                let button = egui::Button::new(
                    egui::RichText::new("Склеить и сохранить").size(16.0).color(egui::Color32::WHITE),
                )
                .fill(ACCENT)
                .rounding(10.0)
                .min_size(egui::vec2(ui.available_width(), 44.0));
                if ui.add_enabled(ready, button).clicked() {
                    self.start(ctx);
                }
                if !idle {
                    ui.add(egui::ProgressBar::new(self.progress).fill(ACCENT).show_percentage());
                }
                ui.colored_label(MUTED, &self.status);
                if let Some(path) = &self.result {
                    if ui.button("Показать файл").clicked() {
                        if let Err(e) = reveal(path) {
                            self.status = format!("Не удалось открыть папку: {e}");
                        }
                    }
                }
            });
        });
    }
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([480.0, 780.0])
            .with_min_inner_size([380.0, 480.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };
    eframe::run_native(
        "Склейка видео",
        options,
        Box::new(|cc| {
            setup_style(&cc.egui_ctx);
            Ok(Box::new(App::default()))
        }),
    )
}
