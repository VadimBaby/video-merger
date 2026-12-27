#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use eframe::egui;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::thread;

/// Значок окна. На Mac у него прозрачные поля, как у остальных значков в Dock
#[cfg(target_os = "macos")]
const ICON: &[u8] = include_bytes!("../assets/icon-mac.png");
#[cfg(not(target_os = "macos"))]
const ICON: &[u8] = include_bytes!("../assets/icon.png");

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
/// Форматы результата: расширение и подсказка под переключателем
const FORMATS: [(&str, &str); 4] = [
    ("mp4", "Открывается везде: телефоны, соцсети, мессенджеры"),
    ("mov", "Для Apple и монтажных программ"),
    ("mkv", "Открытый формат, удобен для архива"),
    ("avi", "Для старых плееров и телевизоров"),
];
/// Пресеты целевого веса файла в мегабайтах. В Settings::level идут сразу после «Своё»
const LIMITS: [f64; 2] = [15.0, 50.0];
/// Самый короткий кусок, который можно оставить при обрезке, в секундах
const MIN_CLIP: f64 = 0.5;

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
    /// Длительность исходного файла
    duration: f64,
    sound: bool,
    /// Начало и конец оставляемого куска, в секундах
    start: f64,
    end: f64,
    /// Число поворотов на 90° по часовой стрелке: 0–3
    rotation: u8,
}

impl Clip {
    /// Длительность после обрезки
    fn length(&self) -> f64 {
        self.end - self.start
    }
}

/// Фильтр поворота. Поворот из метаданных телефона FFmpeg применяет сам, это добавка к нему
fn rotate_filter(rotation: u8) -> &'static str {
    match rotation {
        1 => "transpose=1,",
        2 => "hflip,vflip,",
        3 => "transpose=2,",
        _ => "",
    }
}

#[derive(Clone)]
struct Settings {
    through_black: bool,
    custom_transition: bool,
    custom_fade: bool,
    transition: f64,
    fade: f64,
    short_side: u32,
    vertical: bool,
    fps: u32,
    level: usize,
    custom_mbps: f64,
    /// Номер в FORMATS
    format: usize,
    music: Option<PathBuf>,
    /// 0 — только видео, 50 — поровну, 100 — только музыка
    balance: f64,
    music_start: f64,
    loop_music: bool,
    /// Трек и его длительность в секундах
    music_info: Option<(PathBuf, f64)>,
}

impl Settings {
    /// Громкость (видео, музыки) от 0 до 1
    fn volumes(&self) -> (f64, f64) {
        let b = self.balance / 100.0;
        ((2.0 * (1.0 - b)).min(1.0), (2.0 * b).min(1.0))
    }

    fn size(&self) -> (u32, u32) {
        let long = self.short_side * 16 / 9;
        if self.vertical { (self.short_side, long) } else { (long, self.short_side) }
    }

    /// Лимит веса в МБ, если выбран такой пресет
    fn limit_mb(&self) -> Option<f64> {
        self.level
            .checked_sub(CUSTOM + 1)
            .and_then(|i| LIMITS.get(i).copied())
    }

    /// Битрейт звука в кбит/с. При жёстком лимите веса звук ужимается вместе с видео
    fn audio_kbps(&self, seconds: f64) -> f64 {
        let Some(mb) = self.limit_mb() else { return 192.0 };
        let total = mb * 8000.0 / seconds.max(0.1);
        if total < 500.0 {
            64.0
        } else if total < 1200.0 {
            96.0
        } else {
            128.0
        }
    }

    /// Битрейт видео в Мбит/с. Длина ролика нужна для пресетов веса
    fn mbps(&self, seconds: f64) -> f64 {
        if self.level == CUSTOM {
            return self.custom_mbps;
        }
        let (w, h) = self.size();
        let pixels = f64::from(w * h * self.fps);
        match self.limit_mb() {
            None => pixels * LEVELS[self.level].2 / 1e6,
            Some(mb) => {
                // 5% запаса на служебные данные файла
                let total = mb * 8000.0 * 0.95 / seconds.max(0.1);
                let video = (total - self.audio_kbps(seconds)).max(0.0) / 1000.0;
                // Короткий ролик незачем раздувать выше максимального качества
                video.min(pixels * LEVELS[0].2 / 1e6)
            }
        }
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
    let mut inputs: Vec<OsString> = Vec::new();

    let mut filters = Vec::new();
    let mut durations = Vec::new();

    for (i, clip) in files.iter().enumerate() {
        let file = &clip.path;
        let (_, has_audio) = probe(file)?;
        // Длительность, кратная кадру, чтобы переходы не "уплывали"
        let d = (clip.length() * fps).floor() / fps;
        if d <= 0.0 || (n > 1 && d <= 2.0 * t) {
            return Err(format!(
                "Видео слишком короткое для такого перехода: {}",
                file.display()
            ));
        }
        durations.push(d);
        // -ss и -t перед -i обрезают и видео, и звук
        inputs.push("-ss".into());
        inputs.push(format!("{:.3}", clip.start).into());
        inputs.push("-t".into());
        inputs.push(format!("{:.3}", clip.length()).into());
        inputs.push("-i".into());
        inputs.push(file.into());

        let rotate = rotate_filter(clip.rotation);
        filters.push(format!(
            "[{i}:v:0]{rotate}scale={w}:{h}:force_original_aspect_ratio=decrease,\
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

    if let Some(music) = &s.music {
        let (length, _) = probe(music)?;
        let from = s.music_start.min((length - 1.0).max(0.0));
        let (video_volume, music_volume) = s.volumes();
        // Повторяем кусок от выбранной секунды столько раз, сколько нужно
        let looping = if s.loop_music {
            let times = (total / (length - from).max(0.5)).ceil();
            format!("aloop=loop={times:.0}:size=2147483647,")
        } else {
            String::new()
        };
        inputs.push("-i".into());
        inputs.push(music.into());
        filters.push(format!(
            "[{n}:a:0]aresample=48000,aformat=sample_rates=48000:channel_layouts=stereo,\
             atrim=start={from:.3},asetpts=PTS-STARTPTS,{looping}volume={music_volume:.3},\
             apad,atrim=duration={total:.6},asetpts=N/SR/TB[music]"
        ));
        filters.push(format!("[{audio}]volume={video_volume:.3}[voice]"));
        filters.push(
            "[voice][music]amix=inputs=2:duration=first:normalize=0,\
             alimiter=limit=0.95:level=false[mix]"
                .to_string(),
        );
        audio = "mix".to_string();
    }

    // Затухание картинки и звука в конце
    let fade = s.fade.min(total);
    let start = total - fade;
    filters.push(format!("[{video}]fade=t=out:st={start:.6}:d={fade:.3}[vout]"));
    filters.push(format!("[{audio}]afade=t=out:st={start:.6}:d={fade:.3}[aout]"));

    let graph = filters.join(";");
    let audio_kbps = s.audio_kbps(total);
    let mut video_kbps = s.mbps(total) * 1000.0;
    let encoder = Encoder { inputs, graph, total, tx, ctx };

    let Some(limit) = s.limit_mb() else {
        return encoder.run(video_kbps, audio_kbps, None, output, (0.0, 1.0));
    };

    // Под заданный вес кодируем в два прохода: так размер получается точным
    let limit_bytes = limit * 1e6;
    let logs = std::env::temp_dir().join(format!("video_merger-pass-{}", std::process::id()));
    std::fs::create_dir_all(&logs).map_err(|e| format!("Нет доступа к временной папке: {e}"))?;
    let log = logs.join("x264");
    let mut size = 0.0;
    let mut result = Ok(());
    // Если файл всё же вышел больше лимита, снижаем битрейт и повторяем
    for _ in 0..3 {
        if video_kbps < 50.0 {
            result = Err(format!(
                "Ролик слишком длинный, чтобы уложить его в {limit:.0} МБ. Обрежьте клипы или выберите другое сжатие"
            ));
            break;
        }
        result = encoder
            .run(video_kbps, audio_kbps, Some((1, log.as_path())), output, (0.0, 0.5))
            .and_then(|_| {
                encoder.run(video_kbps, audio_kbps, Some((2, log.as_path())), output, (0.5, 0.5))
            });
        if result.is_err() {
            break;
        }
        size = std::fs::metadata(output).map_err(|e| e.to_string())?.len() as f64;
        if size <= limit_bytes {
            break;
        }
        video_kbps *= limit_bytes / size * 0.97;
    }
    let _ = std::fs::remove_dir_all(&logs);
    result?;
    if size > limit_bytes {
        return Err(format!(
            "Файл сохранён, но весит {:.1} МБ вместо {limit:.0}. Выберите 720p или обрежьте клипы",
            size / 1e6
        ));
    }
    Ok(())
}

fn has_extension(path: &Path, ext: &str) -> bool {
    path.extension().is_some_and(|e| e.eq_ignore_ascii_case(ext))
}

/// Всё, что не меняется между проходами кодирования
struct Encoder<'a> {
    inputs: Vec<OsString>,
    graph: String,
    total: f64,
    tx: &'a Sender<Msg>,
    ctx: &'a egui::Context,
}

impl Encoder<'_> {
    /// Один запуск FFmpeg. `pass` — номер прохода и файл статистики,
    /// `span` — какую часть полосы прогресса занимает запуск
    fn run(
        &self,
        video_kbps: f64,
        audio_kbps: f64,
        pass: Option<(u8, &Path)>,
        output: &Path,
        span: (f64, f64),
    ) -> Result<(), String> {
        let mut cmd = command();
        cmd.args(["-y", "-v", "error", "-nostats", "-progress", "pipe:1"])
            .args(&self.inputs)
            .arg("-filter_complex")
            .arg(&self.graph)
            .args(["-map", "[vout]", "-map", "[aout]"])
            .args(["-c:v", "libx264", "-preset", "medium", "-b:v"])
            .arg(format!("{video_kbps:.0}k"))
            .arg("-maxrate")
            .arg(format!("{:.0}k", video_kbps * 1.5))
            .arg("-bufsize")
            .arg(format!("{:.0}k", video_kbps * 2.0))
            // В AVI со звуком AAC многие плееры не дружат, поэтому там AC-3
            .args(["-c:a", if has_extension(output, "avi") { "ac3" } else { "aac" }, "-b:a"])
            .arg(format!("{audio_kbps:.0}k"));
        if let Some((number, log)) = pass {
            cmd.arg("-pass").arg(number.to_string()).arg("-passlogfile").arg(log);
        }
        // Первый проход только собирает статистику, файл не пишется
        if matches!(pass, Some((1, _))) {
            cmd.args(["-f", "null", "-"]);
        } else {
            // Оглавление в начале файла есть только у MP4 и MOV
            if has_extension(output, "mp4") || has_extension(output, "mov") {
                cmd.args(["-movflags", "+faststart"]);
            }
            cmd.arg(output);
        }
        let mut child = cmd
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
                    let done = (us / 1e6 / self.total).clamp(0.0, 1.0);
                    let _ = self.tx.send(Msg::Progress((span.0 + done * span.1) as f32));
                    self.ctx.request_repaint();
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
}

const THUMB: usize = 96;
const PREVIEW_FPS: f64 = 10.0;

/// Кадры первых секунд клипа (с учётом обрезки и поворота): первый служит превью, все вместе проигрываются при наведении
struct Preview {
    /// Для какой обрезки и поворота сделаны кадры
    key: FrameKey,
    rx: Receiver<Vec<u8>>,
    frames: Vec<egui::TextureHandle>,
    hover_since: Option<f64>,
}

impl Preview {
    fn start(clip: &Clip, ctx: &egui::Context) -> Self {
        let (tx, rx) = channel();
        let (path, ctx) = (clip.path.clone(), ctx.clone());
        let (from, rotation) = (clip.start, clip.rotation);
        let seconds = clip.length().min(5.0);
        thread::spawn(move || {
            let rotate = rotate_filter(rotation);
            let filter = format!(
                "{rotate}fps={PREVIEW_FPS},scale={THUMB}:{THUMB}:force_original_aspect_ratio=increase,\
                 crop={THUMB}:{THUMB}"
            );
            let child = command()
                .args(["-v", "error", "-ss"])
                .arg(format!("{from:.3}"))
                .arg("-t")
                .arg(format!("{seconds:.3}"))
                .arg("-i")
                .arg(path)
                .args(["-an", "-vf", filter.as_str()])
                .args(["-pix_fmt", "rgba", "-f", "rawvideo", "pipe:1"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn();
            let Ok(mut child) = child else { return };
            if let Some(mut out) = child.stdout.take() {
                let mut frame = vec![0u8; THUMB * THUMB * 4];
                while out.read_exact(&mut frame).is_ok() && tx.send(frame.clone()).is_ok() {
                    ctx.request_repaint();
                }
            }
            let _ = child.wait();
        });
        let key = frame_key(clip.start, clip.rotation);
        Self { key, rx, frames: Vec::new(), hover_since: None }
    }

    fn show(&mut self, ui: &mut egui::Ui) -> egui::Response {
        while let Ok(data) = self.rx.try_recv() {
            let image = egui::ColorImage::from_rgba_unmultiplied([THUMB, THUMB], &data);
            let texture = ui.ctx().load_texture("preview", image, egui::TextureOptions::LINEAR);
            self.frames.push(texture);
        }
        let (rect, response) = ui.allocate_exact_size(egui::vec2(48.0, 48.0), egui::Sense::click());
        let now = ui.input(|i| i.time);
        let mut index = 0;
        if response.hovered() && !self.frames.is_empty() {
            let since = *self.hover_since.get_or_insert(now);
            index = ((now - since) * PREVIEW_FPS) as usize % self.frames.len();
            ui.ctx()
                .request_repaint_after(std::time::Duration::from_millis(50));
        } else {
            self.hover_since = None;
        }
        ui.painter().rect_filled(rect, 8.0, CARD);
        if let Some(texture) = self.frames.get(index) {
            egui::Image::new(texture).rounding(8.0).paint_at(ui, rect);
        }
        response
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text("Обрезать и повернуть")
    }
}

const STILL: usize = 176;

/// Время в миллисекундах и поворот: по ним видно, устарел ли кадр
type FrameKey = (u64, u8);

fn frame_key(time: f64, rotation: u8) -> FrameKey {
    ((time * 1000.0) as u64, rotation)
}

/// Один кадр в точке реза. Одновременно работает не больше одного FFmpeg
#[derive(Default)]
struct Still {
    loaded: Option<FrameKey>,
    pending: Option<(FrameKey, Receiver<Vec<u8>>)>,
    texture: Option<egui::TextureHandle>,
}

impl Still {
    fn show(&mut self, ui: &mut egui::Ui, path: &Path, time: f64, rotation: u8) {
        if let Some((key, rx)) = &self.pending {
            if let Ok(data) = rx.try_recv() {
                if data.len() == STILL * STILL * 4 {
                    let image = egui::ColorImage::from_rgba_unmultiplied([STILL, STILL], &data);
                    let options = egui::TextureOptions::LINEAR;
                    self.texture = Some(ui.ctx().load_texture("still", image, options));
                }
                self.loaded = Some(*key);
                self.pending = None;
            }
        }
        let wanted = frame_key(time, rotation);
        if self.pending.is_none() && self.loaded != Some(wanted) {
            let (tx, rx) = channel();
            let (path, ctx) = (path.to_path_buf(), ui.ctx().clone());
            thread::spawn(move || {
                let rotate = rotate_filter(rotation);
                let filter = format!(
                    "{rotate}scale={STILL}:{STILL}:force_original_aspect_ratio=decrease,\
                     pad={STILL}:{STILL}:(ow-iw)/2:(oh-ih)/2:color=0x121318"
                );
                let data = command()
                    .args(["-v", "error", "-ss"])
                    .arg(format!("{time:.3}"))
                    .arg("-i")
                    .arg(path)
                    .args(["-frames:v", "1", "-an", "-vf", filter.as_str()])
                    .args(["-pix_fmt", "rgba", "-f", "rawvideo", "pipe:1"])
                    .stdin(Stdio::null())
                    .output()
                    .map_or_else(|_| Vec::new(), |out| out.stdout);
                let _ = tx.send(data);
                ctx.request_repaint();
            });
            self.pending = Some((wanted, rx));
        }
        let size = egui::Vec2::splat(STILL as f32);
        let (rect, _) = ui.allocate_exact_size(size, egui::Sense::hover());
        ui.painter().rect_filled(rect, 8.0, CARD);
        if let Some(texture) = &self.texture {
            egui::Image::new(texture).rounding(8.0).paint_at(ui, rect);
        }
    }
}

/// Открытое окно обрезки
struct Editor {
    id: u64,
    first: Still,
    last: Still,
}

const SIZES: [u32; 4] = [720, 1080, 1440, 2160];
const RATES: [u32; 5] = [24, 25, 30, 50, 60];

/// Сохранённый набор настроек. Музыка, клипы и их обрезка в пресет не входят
struct Preset {
    name: String,
    /// Настройки в виде "ключ=значение;..." (см. Settings::encode)
    data: String,
}

impl Settings {
    fn encode(&self) -> String {
        // Свой битрейт важен только когда он выбран, иначе пресет "перестанет совпадать"
        let mbps = if self.level == CUSTOM { self.custom_mbps } else { 0.0 };
        format!(
            "black={};ct={};cf={};tr={};fade={};side={};vertical={};fps={};level={};mbps={mbps};\
             format={};balance={};loop={}",
            self.through_black,
            self.custom_transition,
            self.custom_fade,
            self.transition,
            self.fade,
            self.short_side,
            self.vertical,
            self.fps,
            self.level,
            self.format,
            self.balance,
            self.loop_music,
        )
    }

    /// Применяет пресет. Неизвестные и испорченные значения пропускаются
    fn apply(&mut self, data: &str) {
        for (key, value) in data.split(';').filter_map(|pair| pair.split_once('=')) {
            let flag = value.parse::<bool>().ok();
            let number = value.parse::<f64>().ok().filter(|v| v.is_finite());
            let whole = value.parse::<u32>().ok();
            let index = value.parse::<usize>().ok();
            match key {
                "black" => self.through_black = flag.unwrap_or(self.through_black),
                "ct" => self.custom_transition = flag.unwrap_or(self.custom_transition),
                "cf" => self.custom_fade = flag.unwrap_or(self.custom_fade),
                "vertical" => self.vertical = flag.unwrap_or(self.vertical),
                "loop" => self.loop_music = flag.unwrap_or(self.loop_music),
                "tr" => self.transition = number.map_or(self.transition, |v| v.clamp(0.2, 3.0)),
                "fade" => self.fade = number.map_or(self.fade, |v| v.clamp(0.2, 5.0)),
                "balance" => self.balance = number.map_or(self.balance, |v| v.clamp(0.0, 100.0)),
                "mbps" => {
                    if let Some(v) = number.filter(|v| *v > 0.0) {
                        self.custom_mbps = v.clamp(0.5, 200.0);
                    }
                }
                "side" => {
                    self.short_side = whole.filter(|v| SIZES.contains(v)).unwrap_or(self.short_side)
                }
                "fps" => self.fps = whole.filter(|v| RATES.contains(v)).unwrap_or(self.fps),
                "level" => {
                    self.level = index
                        .filter(|v| *v <= CUSTOM + LIMITS.len())
                        .unwrap_or(self.level)
                }
                "format" => {
                    self.format = index.filter(|v| *v < FORMATS.len()).unwrap_or(self.format)
                }
                _ => {}
            }
        }
    }
}

/// Файл пресетов в папке настроек пользователя
fn presets_path() -> Option<PathBuf> {
    let var = |name: &str| std::env::var_os(name).map(PathBuf::from);
    let dir = if cfg!(windows) {
        var("APPDATA")?
    } else if cfg!(target_os = "macos") {
        var("HOME")?.join("Library/Application Support")
    } else {
        var("HOME")?.join(".config")
    };
    Some(dir.join("video_merger").join("presets.txt"))
}

/// Одна строка файла — один пресет: название, табуляция, настройки
fn load_presets() -> Vec<Preset> {
    let text = presets_path()
        .and_then(|path| std::fs::read_to_string(path).ok())
        .unwrap_or_default();
    text.lines()
        .filter_map(|line| line.split_once('\t'))
        .map(|(name, data)| Preset { name: name.into(), data: data.into() })
        .collect()
}

fn save_presets(presets: &[Preset]) -> std::io::Result<()> {
    let path = presets_path()
        .ok_or_else(|| std::io::Error::other("не найдена папка настроек"))?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let text: String = presets
        .iter()
        .map(|p| format!("{}\t{}\n", p.name, p.data))
        .collect();
    // Сначала во временный файл, чтобы сбой не испортил сохранённое
    let part = path.with_extension("part");
    std::fs::write(&part, text)?;
    std::fs::rename(part, path)
}

struct App {
    presets: Vec<Preset>,
    preset_name: String,
    previews: std::collections::HashMap<u64, Preview>,
    editing: Option<Editor>,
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
            presets: load_presets(),
            preset_name: String::new(),
            files: Vec::new(),
            previews: Default::default(),
            editing: None,
            next_id: 0,
            result: None,
            settings: Settings {
                through_black: false,
                custom_transition: false,
                custom_fade: false,
                transition: 1.0,
                fade: 2.0,
                short_side: 1080,
                vertical: false,
                fps: 30,
                level: 1,
                format: 0,
                custom_mbps: 8.0,
                music: None,
                balance: 15.0,
                music_start: 0.0,
                loop_music: true,
                music_info: None,
            },
            progress: 0.0,
            status: String::new(),
            job: None,
        }
    }
}

const EXTENSIONS: [&str; 14] = [
    "mp4", "mov", "avi", "mkv", "webm", "m4v", "wmv", "flv", "3gp", "mpg", "mpeg", "ts", "mts", "m2ts",
];
const ACCENT: egui::Color32 = egui::Color32::from_rgb(99, 102, 241);
const CARD: egui::Color32 = egui::Color32::from_rgb(18, 19, 24);
const TRACK: egui::Color32 = egui::Color32::from_rgb(26, 27, 34);
const MUTED: egui::Color32 = egui::Color32::from_rgb(139, 141, 152);

fn setup_style(ctx: &egui::Context) {
    ctx.set_theme(egui::Theme::Dark);
    ctx.all_styles_mut(|style| {
        style.spacing.item_spacing = egui::vec2(8.0, 10.0);
        style.spacing.button_padding = egui::vec2(10.0, 5.0);
        style.spacing.slider_width = 220.0;
        let v = &mut style.visuals;
        v.panel_fill = egui::Color32::from_rgb(9, 9, 11);
        v.widgets.inactive.weak_bg_fill = TRACK;
        v.widgets.inactive.bg_fill = TRACK;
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
                        self.files.push(Clip {
                            id,
                            path,
                            duration,
                            sound: true,
                            start: 0.0,
                            end: duration,
                            rotation: 0,
                        });
                        self.status.clear();
                    }
                    Err(e) => self.status = e,
                }
            }
        }
    }

    /// Длительность результата в секундах
    fn total_length(&self) -> f64 {
        let sum: f64 = self.files.iter().map(Clip::length).sum();
        let overlap = self.files.len().saturating_sub(1) as f64 * self.settings.transition;
        (sum - overlap).max(0.0)
    }

    /// Примерные длительность (с) и размер (МБ) результата
    fn estimate(&self) -> (f64, f64) {
        let s = &self.settings;
        let total = self.total_length();
        let kbps = s.mbps(total) * 1000.0 + s.audio_kbps(total);
        (total, kbps * total / 8000.0)
    }

    fn start(&mut self, ctx: &egui::Context) {
        let ext = FORMATS[self.settings.format].0;
        let Some(mut output) = rfd::FileDialog::new()
            .add_filter(ext.to_uppercase(), &[ext])
            .set_file_name(format!("result.{ext}"))
            .save_file()
        else {
            return;
        };
        output.set_extension(ext);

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
        let height = if self.files.is_empty() { 120.0 } else { 64.0 };
        let size = egui::vec2(ui.available_width(), height);
        let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
        let dragging = ui.ctx().input(|i| !i.raw.hovered_files.is_empty());
        let active = dragging || response.hovered();

        let fill = if dragging { ACCENT.gamma_multiply(0.2) } else { CARD };
        let border = if active { ACCENT } else { MUTED.gamma_multiply(0.4) };
        ui.painter()
            .rect(rect, 14.0, fill, egui::Stroke::new(1.5, border));
        let title = if dragging { "Отпустите, чтобы добавить" } else { "Перетащите видео сюда" };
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
        self.previews
            .retain(|id, _| self.files.iter().any(|c| c.id == *id));
        let any = self.files.iter().any(|c| c.sound);
        let text = if any { "Отключить звук везде" } else { "Включить звук везде" };
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Клипы").size(16.0).strong());
            ui.colored_label(MUTED, format!("{}/{MAX_VIDEOS}", self.files.len()));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let button = egui::Button::new(text).small();
                if ui.add_enabled(!self.files.is_empty(), button).clicked() {
                    self.files.iter_mut().for_each(|c| c.sound = !any);
                }
            });
        });

        let (mut moved, mut remove, mut edit) = (None, None, None);
        let count = self.files.len();
        for (i, clip) in self.files.iter_mut().enumerate() {
            let row = egui::Frame::none()
                .fill(TRACK)
                .rounding(12.0)
                .inner_margin(10.0)
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let (r, handle) =
                            ui.allocate_exact_size(egui::vec2(14.0, 18.0), egui::Sense::drag());
                        for dy in [-5.0, 0.0, 5.0] {
                            for dx in [-3.0, 3.0] {
                                let dot = r.center() + egui::vec2(dx, dy);
                                ui.painter().circle_filled(dot, 1.3, MUTED);
                            }
                        }
                        handle.dnd_set_drag_payload(i);
                        handle.on_hover_cursor(egui::CursorIcon::Grab);
                        ui.colored_label(ACCENT, format!("{:02}", i + 1));
                        if speaker(ui, clip.id, clip.sound).clicked() {
                            clip.sound = !clip.sound;
                        }
                        // Превью переделываем, когда ползунок уже отпущен
                        let key = frame_key(clip.start, clip.rotation);
                        let released = !ui.input(|i| i.pointer.any_down());
                        if released && self.previews.get(&clip.id).is_some_and(|p| p.key != key) {
                            self.previews.remove(&clip.id);
                        }
                        let thumb = self
                            .previews
                            .entry(clip.id)
                            .or_insert_with(|| Preview::start(clip, ui.ctx()))
                            .show(ui);
                        if thumb.clicked() {
                            edit = Some(clip.id);
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let ghost = |text: &str| {
                                egui::Button::new(egui::RichText::new(text).color(MUTED))
                                    .frame(false)
                                    .min_size(egui::vec2(24.0, 26.0))
                            };
                            if ui.add(ghost("×")).clicked() {
                                remove = Some(i);
                            }
                            if scissors(ui).clicked() {
                                edit = Some(clip.id);
                            }
                            ui.add_space(6.0);
                            if ui.add_enabled(i + 1 < count, ghost("⏷")).clicked() {
                                moved = Some((i, i + 1));
                            }
                            if ui.add_enabled(i > 0, ghost("⏶")).clicked() {
                                moved = Some((i, i - 1));
                            }
                            ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                                ui.spacing_mut().item_spacing.y = 2.0;
                                ui.add_space(6.0);
                                let name = clip.path.file_name().unwrap_or_default().to_string_lossy();
                                let label = egui::Label::new(name.as_ref())
                                    .truncate()
                                    .selectable(false)
                                    .sense(egui::Sense::click_and_drag());
                                let response = ui.add(label);
                                response.dnd_set_drag_payload(i);
                                if response.clicked() {
                                    edit = Some(clip.id);
                                }
                                let seconds = clip.length().round() as u64;
                                let mut time = format!("{}:{:02}", seconds / 60, seconds % 60);
                                if clip.start > 0.0 || clip.end < clip.duration {
                                    time.push_str("  •  обрезано");
                                }
                                if clip.rotation > 0 {
                                    let degrees = u16::from(clip.rotation) * 90;
                                    time.push_str(&format!("  •  поворот {degrees}°"));
                                }
                                ui.label(egui::RichText::new(time).small().color(MUTED));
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
        if let Some(id) = edit {
            self.editing = Some(Editor { id, first: Still::default(), last: Still::default() });
        }
    }

    /// Окно обрезки и поворота
    fn trim_window(&mut self, ctx: &egui::Context) {
        let Some(editor) = &mut self.editing else { return };
        let Some(clip) = self.files.iter_mut().find(|c| c.id == editor.id) else {
            self.editing = None;
            return;
        };
        let (mut open, mut done) = (true, false);
        egui::Window::new("Обрезка и поворот")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.set_width(STILL as f32 * 2.0 + 8.0);
                let name = clip.path.file_name().unwrap_or_default().to_string_lossy();
                ui.add(egui::Label::new(name.as_ref()).truncate());

                ui.horizontal(|ui| {
                    editor.first.show(ui, &clip.path, clip.start, clip.rotation);
                    // Ровно в конце файла кадра уже нет, берём чуть раньше
                    let last = (clip.end - 0.1).max(clip.start);
                    editor.last.show(ui, &clip.path, last, clip.rotation);
                });

                let gap = MIN_CLIP.min(clip.duration);
                ui.spacing_mut().slider_width = 250.0;
                ui.colored_label(MUTED, "Начало");
                if ui.add(time_slider(&mut clip.start, clip.duration)).changed() {
                    clip.start = clip.start.min(clip.end - gap).max(0.0);
                }
                ui.colored_label(MUTED, "Конец");
                if ui.add(time_slider(&mut clip.end, clip.duration)).changed() {
                    clip.end = clip.end.max(clip.start + gap).min(clip.duration);
                }
                ui.label(format!("Останется {} из {}", clock(clip.length()), clock(clip.duration)));

                ui.horizontal(|ui| {
                    if ui.button("Повернуть на 90°").clicked() {
                        clip.rotation = (clip.rotation + 1) % 4;
                    }
                    if ui.button("Сбросить").clicked() {
                        (clip.start, clip.end, clip.rotation) = (0.0, clip.duration, 0);
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        done = ui.button("Готово").clicked();
                    });
                });
            });
        if !open || done || ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.editing = None;
        }
    }

    fn music_zone(&mut self, ui: &mut egui::Ui) {
        let size = egui::vec2(ui.available_width(), 52.0);
        let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
        let dragging = ui.ctx().input(|i| {
            i.raw.hovered_files.iter().any(|f| {
                f.path
                    .as_ref()
                    .and_then(|p| p.extension()?.to_str())
                    .is_some_and(|e| AUDIO_EXT.contains(&e.to_lowercase().as_str()))
            })
        });
        let active = dragging || response.hovered();
        if dragging {
            ui.painter().rect_filled(rect, 12.0, ACCENT.gamma_multiply(0.15));
        }
        let color = if active { ACCENT } else { MUTED.gamma_multiply(0.6) };
        let r = rect.shrink(1.0);
        let path = [r.left_top(), r.right_top(), r.right_bottom(), r.left_bottom(), r.left_top()];
        ui.painter()
            .extend(egui::Shape::dashed_line(&path, (1.0, color), 5.0, 4.0));
        let text = match &self.settings.music {
            Some(m) => {
                let name = m.file_name().unwrap_or_default().to_string_lossy();
                let short: String = name.chars().take(32).collect();
                format!("♫  {short}   ·   × убрать")
            }
            None => "♫  Добавить музыку или перетащить файл".into(),
        };
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            text,
            egui::FontId::proportional(13.0),
            if active { egui::Color32::WHITE } else { MUTED },
        );
        if response.on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
            if self.settings.music.is_some() {
                self.settings.music = None;
            } else {
                self.settings.music = rfd::FileDialog::new()
                    .add_filter("Музыка", &AUDIO_EXT)
                    .pick_file();
            }
        }
    }

    fn music_options(&mut self, ui: &mut egui::Ui) {
        let s = &mut self.settings;
        let Some(path) = s.music.clone() else {
            s.music_info = None;
            return;
        };
        if s.music_info.as_ref().map(|m| &m.0) != Some(&path) {
            let length = probe(&path).map_or(0.0, |p| p.0);
            s.music_info = Some((path, length));
            s.music_start = 0.0;
        }
        let last = s.music_info.as_ref().map_or(0.0, |m| (m.1 - 1.0).max(0.0));
        ui.spacing_mut().slider_width = ui.available_width() - 8.0;

        let (video, music) = s.volumes();
        ui.horizontal(|ui| {
            ui.colored_label(MUTED, format!("Звук видео {:.0}%", video * 100.0));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.colored_label(MUTED, format!("Музыка {:.0}%", music * 100.0));
            });
        });
        ui.add(egui::Slider::new(&mut s.balance, 0.0..=100.0).show_value(false));

        ui.horizontal(|ui| {
            ui.colored_label(MUTED, "Начать музыку с");
            ui.add(
                egui::DragValue::new(&mut s.music_start)
                    .range(0.0..=last)
                    .speed(1.0)
                    .custom_formatter(|v, _| {
                        let v = v as u64;
                        format!("{}:{:02}", v / 60, v % 60)
                    })
                    .custom_parser(|text| {
                        text.trim().split(':').try_fold(0.0, |total, part| {
                            part.parse::<f64>().ok().map(|v| total * 60.0 + v)
                        })
                    }),
            );
        });
        ui.add(egui::Slider::new(&mut s.music_start, 0.0..=last).show_value(false));
        ui.checkbox(&mut s.loop_music, "Зациклить, если трек короче видео");
    }

    fn presets_card(&mut self, ui: &mut egui::Ui) {
        title(ui, "Пресеты");
        let current = self.settings.encode();
        let (mut apply, mut remove) = (None, None);
        for (i, preset) in self.presets.iter().enumerate() {
            let active = preset.data == current;
            ui.horizontal(|ui| {
                let width = ui.available_width() - 32.0;
                let color = if active { egui::Color32::WHITE } else { MUTED };
                let fill = if active { ACCENT } else { TRACK };
                let button = egui::Button::new(egui::RichText::new(&preset.name).color(color))
                    .wrap_mode(egui::TextWrapMode::Truncate)
                    .fill(fill)
                    .min_size(egui::vec2(width, 32.0));
                if ui.add_sized([width, 32.0], button).clicked() {
                    apply = Some(i);
                }
                let cross = egui::Button::new(egui::RichText::new("×").color(MUTED)).frame(false);
                if ui.add(cross).on_hover_text("Удалить пресет").clicked() {
                    remove = Some(i);
                }
            });
        }
        if self.presets.is_empty() {
            ui.colored_label(MUTED, "Настройте экспорт и сохраните под своим именем");
        }

        let mut save = false;
        ui.horizontal(|ui| {
            let field = egui::TextEdit::singleline(&mut self.preset_name)
                .hint_text("Название, например «Для Telegram»")
                .char_limit(40)
                .margin(egui::vec2(10.0, 7.0))
                .desired_width(ui.available_width() - 120.0);
            let response = ui.add(field);
            let enter = response.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let filled = !self.preset_name.trim().is_empty();
            let button = egui::Button::new("Сохранить")
                .min_size(egui::vec2(ui.available_width(), 32.0));
            save = ui.add_enabled(filled, button).clicked() || (enter && filled);
        });

        if let Some(i) = apply {
            self.settings.apply(&self.presets[i].data);
        }
        let changed = save || remove.is_some();
        if let Some(i) = remove {
            self.presets.remove(i);
        }
        if save {
            // Табуляция и перенос строки разделяют записи в файле
            let name = self.preset_name.trim().replace(['\t', '\n', '\r'], " ");
            // Пресет с тем же названием перезаписывается
            match self.presets.iter_mut().find(|p| p.name == name) {
                Some(preset) => preset.data = self.settings.encode(),
                None => self.presets.push(Preset { name, data: self.settings.encode() }),
            }
            self.preset_name.clear();
        }
        if changed {
            if let Err(e) = save_presets(&self.presets) {
                self.status = format!("Не удалось сохранить пресеты: {e}");
            }
        }
    }

    fn transitions_card(&mut self, ui: &mut egui::Ui) {
        let s = &mut self.settings;
        title(ui, "Переходы и звук");
        ui.colored_label(MUTED, "Длительность перехода");
        duration(ui, "tr", &mut s.transition, &mut s.custom_transition, [0.5, 1.0, 1.5, 2.0], 3.0);
        let i = usize::from(s.through_black);
        if let Some(i) = segmented(ui, "kind", i, &["Перекрёстный", "Через затемнение"], &[]) {
            s.through_black = i == 1;
        }
        ui.colored_label(MUTED, "Затухание в конце");
        duration(ui, "fade", &mut s.fade, &mut s.custom_fade, [1.0, 2.0, 3.0, 4.0], 5.0);
    }

    fn export_card(&mut self, ui: &mut egui::Ui) {
        let total = self.total_length();
        let s = &mut self.settings;
        title(ui, "Параметры экспорта");
        ui.colored_label(MUTED, "Формат");
        let icons = [egui::vec2(18.0, 10.0), egui::vec2(10.0, 18.0)];
        if let Some(i) = segmented(ui, "ar", usize::from(s.vertical), &["16:9", "9:16"], &icons) {
            s.vertical = i == 1;
        }
        ui.colored_label(MUTED, "Тип файла");
        let types = ["MP4", "MOV", "MKV", "AVI"];
        if let Some(i) = segmented(ui, "type", s.format, &types, &[]) {
            s.format = i;
        }
        ui.colored_label(MUTED, FORMATS[s.format].1);
        ui.colored_label(MUTED, "Разрешение");
        let i = SIZES.iter().position(|v| *v == s.short_side).unwrap_or(1);
        if let Some(i) = segmented(ui, "res", i, &["720p", "1080p", "2K", "4K"], &[]) {
            s.short_side = SIZES[i];
        }
        ui.colored_label(MUTED, "Кадр/с");
        let i = RATES.iter().position(|v| *v == s.fps).unwrap_or(2);
        if let Some(i) = segmented(ui, "fps", i, &["24", "25", "30", "50", "60"], &[]) {
            s.fps = RATES[i];
        }
        ui.horizontal(|ui| {
            ui.colored_label(MUTED, "Сжатие");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let badge = if s.limit_mb().is_some() && total <= 0.0 {
                    "  по длине ролика  ".to_string()
                } else {
                    format!("  {:.1} Мбит/с  ", s.mbps(total))
                };
                ui.label(egui::RichText::new(badge).small().background_color(TRACK));
            });
        });
        let names = ["Максимум", "Высокое", "Среднее", "Сильное", "Своё"];
        if let Some(i) = segmented(ui, "crf", s.level, &names, &[]) {
            if i == CUSTOM {
                // Без клипов у пресета веса нет битрейта, оставляем прежнее значение
                if s.limit_mb().is_none() || total > 0.0 {
                    s.custom_mbps = s.mbps(total).clamp(0.5, 200.0);
                }
            }
            s.level = i;
        }
        // Второй ряд: пресеты по весу файла. Пока выбран верхний ряд, здесь ничего не подсвечено
        let limits: Vec<String> = LIMITS.iter().map(|mb| format!("До {mb:.0} МБ")).collect();
        let limits: Vec<&str> = limits.iter().map(String::as_str).collect();
        let selected = s.level.checked_sub(CUSTOM + 1).unwrap_or(usize::MAX);
        if let Some(i) = segmented(ui, "limit", selected, &limits, &[]) {
            s.level = CUSTOM + 1 + i;
        }
        if s.level == CUSTOM {
            ui.add(number(&mut s.custom_mbps, 0.5, 200.0).prefix("✏ ").suffix(" Мбит/с"));
        } else if s.level < CUSTOM {
            ui.colored_label(MUTED, LEVELS[s.level].1);
        } else {
            let (w, h) = s.size();
            let bits = s.mbps(total) * 1e6 / f64::from(w * h * s.fps);
            let hint = if total > 0.0 && bits < 0.04 {
                "Картинка будет размытой: выберите 720p или укоротите клипы"
            } else {
                "Битрейт подбирается по длине, кодирование в два прохода (дольше)"
            };
            ui.colored_label(MUTED, hint);
        }
    }
}

fn title(ui: &mut egui::Ui, text: &str) {
    ui.label(egui::RichText::new(text).size(16.0).strong());
}

fn card(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    egui::Frame::none()
        .fill(CARD)
        .stroke(egui::Stroke::new(1.0, egui::Color32::from_white_alpha(18)))
        .rounding(16.0)
        .inner_margin(16.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui);
        });
}

/// Цельный переключатель с плавно скользящей подсветкой
fn segmented(
    ui: &mut egui::Ui,
    id: &str,
    selected: usize,
    labels: &[&str],
    icons: &[egui::Vec2],
) -> Option<usize> {
    let size = egui::vec2(ui.available_width(), 36.0);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    let width = (rect.width() - 6.0) / labels.len() as f32;
    // selected вне диапазона — не подсвечиваем ничего
    let pos = (selected < labels.len()).then(|| {
        ui.ctx()
            .animate_value_with_time(ui.id().with(id), selected as f32, 0.2)
    });
    let cell = |i: f32| {
        egui::Rect::from_min_size(
            rect.min + egui::vec2(3.0 + i * width, 3.0),
            egui::vec2(width, 30.0),
        )
    };
    let painter = ui.painter();
    painter.rect_filled(rect, 11.0, TRACK);
    if let Some(pos) = pos {
        painter.rect_stroke(cell(pos).expand(1.0), 9.0, (2.0, ACCENT.gamma_multiply(0.35)));
        painter.rect_filled(cell(pos), 8.0, ACCENT);
    }
    for (i, label) in labels.iter().enumerate() {
        let color = if i == selected { egui::Color32::WHITE } else { MUTED };
        let mut center = cell(i as f32).center();
        if let Some(icon) = icons.get(i) {
            let r = egui::Rect::from_center_size(center - egui::vec2(24.0, 0.0), *icon);
            painter.rect_stroke(r, 2.0, (1.5, color));
            center.x += 8.0;
        }
        let font = egui::FontId::proportional(12.5);
        painter.text(center, egui::Align2::CENTER_CENTER, label, font, color);
    }
    let clicked = response.clicked();
    let pointer = response.interact_pointer_pos();
    response.on_hover_cursor(egui::CursorIcon::PointingHand);
    pointer.filter(|_| clicked).map(|p| {
        (((p.x - rect.left() - 3.0) / width).max(0.0) as usize).min(labels.len() - 1)
    })
}

/// Пресеты длительности и отдельное поле ввода для своего значения
fn duration(
    ui: &mut egui::Ui,
    id: &str,
    value: &mut f64,
    custom: &mut bool,
    presets: [f64; 4],
    max: f64,
) {
    let labels: Vec<String> = presets
        .iter()
        .map(|v| format!("{v} с").replace('.', ","))
        .chain(["Своё".to_string()])
        .collect();
    let labels: Vec<&str> = labels.iter().map(String::as_str).collect();
    let found = presets.iter().position(|v| v == value);
    let selected = if *custom { 4 } else { found.unwrap_or(4) };
    if let Some(i) = segmented(ui, id, selected, &labels, &[]) {
        *custom = i == 4;
        if let Some(v) = presets.get(i) {
            *value = *v;
        }
    }
    if selected == 4 {
        ui.add(number(value, 0.2, max).prefix("✏ ").suffix(" с"));
    }
}

fn mix(a: egui::Color32, b: egui::Color32, t: f32) -> egui::Color32 {
    let f = |x: u8, y: u8| (f32::from(x) + (f32::from(y) - f32::from(x)) * t) as u8;
    egui::Color32::from_rgb(f(a.r(), b.r()), f(a.g(), b.g()), f(a.b(), b.b()))
}

/// Значок динамика: зелёный — звук есть, красный перечёркнутый — выключен
fn speaker(ui: &mut egui::Ui, id: u64, on: bool) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(30.0, 30.0), egui::Sense::click());
    let t = ui
        .ctx()
        .animate_bool_with_time(egui::Id::new(("sound", id)), on, 0.25);
    let color = mix(
        egui::Color32::from_rgb(224, 108, 108),
        egui::Color32::from_rgb(52, 168, 130),
        t,
    );
    ui.painter()
        .circle_filled(rect.center(), 15.0, color.gamma_multiply(0.16));
    let at = |x: f32, y: f32| rect.min + egui::vec2(x + 4.0, y + 6.0);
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

/// Значок ножниц, нарисованный линиями, чтобы не зависеть от шрифта
fn scissors(ui: &mut egui::Ui) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(24.0, 26.0), egui::Sense::click());
    let color = if response.hovered() { egui::Color32::WHITE } else { MUTED };
    let stroke = egui::Stroke::new(1.4, color);
    let c = rect.center();
    let painter = ui.painter();
    for side in [-1.0, 1.0] {
        let ring = c + egui::vec2(-5.0, 4.0 * side);
        painter.circle_stroke(ring, 2.5, stroke);
        painter.line_segment([ring + egui::vec2(2.0, -side), c + egui::vec2(8.0, -5.0 * side)], stroke);
    }
    response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text("Обрезать и повернуть")
}

/// Секунды в виде 1:05,3
fn clock(seconds: f64) -> String {
    let tenths = (seconds * 10.0).round() as u64;
    format!("{}:{:02},{}", tenths / 600, tenths / 10 % 60, tenths % 10)
}

/// Ползунок времени; значение можно ввести и с клавиатуры (секунды или м:сс)
fn time_slider(value: &mut f64, max: f64) -> egui::Slider<'_> {
    egui::Slider::new(value, 0.0..=max)
        .custom_formatter(|v, _| clock(v))
        .custom_parser(|text| {
            text.trim().replace(',', ".").split(':').try_fold(0.0, |total, part| {
                part.parse::<f64>().ok().map(|v| total * 60.0 + v)
            })
        })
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

        let footer = egui::Frame::none()
            .fill(egui::Color32::from_rgba_unmultiplied(18, 19, 24, 235))
            .inner_margin(16.0);
        egui::TopBottomPanel::bottom("footer").frame(footer).show(ctx, |ui| {
            if !self.files.is_empty() {
                let (seconds, mb) = self.estimate();
                let seconds = seconds.round() as u64;
                ui.vertical_centered(|ui| {
                    let text = format!("Длина {}:{:02}  •  ~{mb:.0} МБ", seconds / 60, seconds % 60);
                    ui.colored_label(MUTED, text);
                });
            }
            let button = egui::Button::new(
                egui::RichText::new("Склеить и сохранить").size(16.0).color(egui::Color32::WHITE),
            )
            .fill(ACCENT)
            .rounding(12.0)
            .min_size(egui::vec2(ui.available_width(), 48.0));
            if ui.add_enabled(idle && !self.files.is_empty(), button).clicked() {
                self.start(ctx);
            }
            if !idle {
                ui.add(egui::ProgressBar::new(self.progress).fill(ACCENT).show_percentage());
            }
            if !self.status.is_empty() {
                egui::ScrollArea::vertical().max_height(70.0).show(ui, |ui| {
                    ui.colored_label(MUTED, &self.status);
                });
            }
            if let Some(path) = &self.result {
                if ui.button("Показать в папке").clicked() {
                    if let Err(e) = reveal(path) {
                        self.status = format!("Не удалось открыть папку: {e}");
                    }
                }
            }
        });

        let frame = egui::Frame::central_panel(&ctx.style()).inner_margin(16.0);
        egui::CentralPanel::default().frame(frame).show(ctx, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                ui.add_enabled_ui(idle, |ui| {
                    card(ui, |ui| {
                        self.file_list(ui);
                        self.drop_zone(ui);
                        self.music_zone(ui);
                        self.music_options(ui);
                    });
                    card(ui, |ui| self.presets_card(ui));
                    card(ui, |ui| self.transitions_card(ui));
                    card(ui, |ui| self.export_card(ui));
                });
            });
        });

        // Во время склейки окно обрезки закрыто
        if self.job.is_none() {
            self.trim_window(ctx);
        } else {
            self.editing = None;
        }
    }
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([460.0, 820.0])
            .with_min_inner_size([430.0, 560.0])
            .with_drag_and_drop(true)
            .with_icon(eframe::icon_data::from_png_bytes(ICON).expect("неверный значок")),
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
