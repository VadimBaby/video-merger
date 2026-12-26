#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use eframe::egui;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::thread;

const MAX_VIDEOS: usize = 10;
const FPS: f64 = 30.0;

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
struct Settings {
    transition: f64,
    fade: f64,
    width: u32,
    height: u32,
    crf: u32,
}

enum Msg {
    Progress(f32),
    Done(Result<PathBuf, String>),
}

fn merge(
    files: &[PathBuf],
    output: &Path,
    s: &Settings,
    tx: &Sender<Msg>,
    ctx: &egui::Context,
) -> Result<(), String> {
    if files.iter().any(|f| f == output) {
        return Err("Нельзя сохранять результат поверх исходного видео".into());
    }

    let n = files.len();
    let t = s.transition;
    let (w, h) = (s.width, s.height);
    let mut cmd = command();
    cmd.args(["-y", "-v", "error", "-nostats", "-progress", "pipe:1"]);

    let mut filters = Vec::new();
    let mut durations = Vec::new();

    for (i, file) in files.iter().enumerate() {
        let (raw, has_audio) = probe(file)?;
        // Длительность, кратная кадру, чтобы переходы не "уплывали"
        let d = (raw * FPS).floor() / FPS;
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
             pad={w}:{h}:(ow-iw)/2:(oh-ih)/2,setsar=1,fps={FPS},format=yuv420p,\
             tpad=stop_mode=clone:stop_duration=1,trim=duration={d:.6},\
             setpts=PTS-STARTPTS,settb=AVTB[v{i}]"
        ));

        // Если звука нет, подставляем тишину
        let source = if has_audio {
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
    for i in 1..n {
        let offset = total - t;
        filters.push(format!(
            "[{video}][v{i}]xfade=transition=fade:duration={t:.3}:offset={offset:.6}[vx{i}]"
        ));
        filters.push(format!("[{audio}][a{i}]acrossfade=d={t:.3}[ax{i}]"));
        video = format!("vx{i}");
        audio = format!("ax{i}");
        total += durations[i] - t;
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
        .args(["-c:v", "libx264", "-preset", "medium", "-crf"])
        .arg(s.crf.to_string())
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
    files: Vec<PathBuf>,
    settings: Settings,
    progress: f32,
    status: String,
    job: Option<Receiver<Msg>>,
}

impl Default for App {
    fn default() -> Self {
        Self {
            files: Vec::new(),
            settings: Settings { transition: 1.0, fade: 2.0, width: 1920, height: 1080, crf: 20 },
            progress: 0.0,
            status: String::new(),
            job: None,
        }
    }
}

impl App {
    fn add(&mut self, paths: impl IntoIterator<Item = PathBuf>) {
        for path in paths {
            if self.files.len() >= MAX_VIDEOS {
                self.status = format!("Можно добавить не больше {MAX_VIDEOS} видео");
                break;
            }
            self.files.push(path);
        }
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
        self.progress = 0.0;
        self.status = "Обработка...".into();
        thread::spawn(move || {
            let result = merge(&files, &output, &settings, &tx, &ctx).map(|_| output);
            let _ = tx.send(Msg::Done(result));
            ctx.request_repaint();
        });
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Some(msg) = self.job.as_ref().and_then(|rx| rx.try_recv().ok()) {
            match msg {
                Msg::Progress(p) => self.progress = p,
                Msg::Done(result) => {
                    self.job = None;
                    self.status = match result {
                        Ok(path) => format!("Готово: {}", path.display()),
                        Err(e) => e,
                    };
                }
            }
        }
        let idle = self.job.is_none();

        // Перетаскивание файлов в окно
        if idle {
            let dropped = ctx.input(|i| i.raw.dropped_files.clone());
            self.add(dropped.into_iter().filter_map(|f| f.path));
        }

        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.add_enabled_ui(idle, |ui| {
                    ui.heading(format!("Видео: {} из {MAX_VIDEOS}", self.files.len()));
                    if ui.button("Добавить видео...").clicked() {
                        if let Some(paths) = rfd::FileDialog::new()
                            .add_filter("Видео", &["mp4", "mov", "m4v", "mkv", "avi", "webm"])
                            .pick_files()
                        {
                            self.add(paths);
                        }
                    }

                    let mut swap = None;
                    let mut remove = None;
                    for (i, file) in self.files.iter().enumerate() {
                        ui.horizontal(|ui| {
                            if ui.button("⬆").clicked() && i > 0 {
                                swap = Some((i, i - 1));
                            }
                            if ui.button("⬇").clicked() && i + 1 < self.files.len() {
                                swap = Some((i, i + 1));
                            }
                            if ui.button("✖").clicked() {
                                remove = Some(i);
                            }
                            let name = file.file_name().unwrap_or_default().to_string_lossy();
                            ui.label(format!("{}. {name}", i + 1));
                        });
                    }
                    if let Some((a, b)) = swap {
                        self.files.swap(a, b);
                    }
                    if let Some(i) = remove {
                        self.files.remove(i);
                    }

                    ui.separator();
                    let s = &mut self.settings;
                    ui.add(egui::Slider::new(&mut s.transition, 0.2..=3.0).text("переход, сек"));
                    ui.add(egui::Slider::new(&mut s.fade, 0.5..=5.0).text("затухание, сек"));
                    ui.add(egui::Slider::new(&mut s.crf, 17..=30).text("сжатие (больше = меньше файл)"));
                    ui.horizontal(|ui| {
                        for (label, w, h) in [
                            ("Горизонтальное", 1920, 1080),
                            ("Вертикальное", 1080, 1920),
                        ] {
                            if ui.radio(s.width == w, label).clicked() {
                                (s.width, s.height) = (w, h);
                            }
                        }
                    });
                });

                ui.separator();
                let ready = idle && !self.files.is_empty();
                if ui.add_enabled(ready, egui::Button::new("Склеить и сохранить")).clicked() {
                    self.start(ctx);
                }
                if !idle {
                    ui.add(egui::ProgressBar::new(self.progress).show_percentage());
                }
                ui.label(&self.status);
            });
        });
    }
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([560.0, 600.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };
    eframe::run_native(
        "Склейка видео",
        options,
        Box::new(|_cc| Ok(Box::new(App::default()))),
    )
}
