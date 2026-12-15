//! REFLEC BEAT `.rb` tune packages: the cover and the tags of a chart, and its BGM.
//!
//! A `.rb` is a ZIP named after the tune's id. `info` is an Apple XML plist, `artwork2x`/`artwork`
//! a PNG and `bgm` the song (M4A). The packs of the iOS and plus games encipher every entry with
//! BFCodec (Blowfish with Konami's changed F function, keyed by an MD5 passphrase); newer packs
//! keep the entries in the clear, which `info` tells apart. The song is written out decrypted in
//! the temp folder while the preview is open: rf-player takes a path, not bytes.

use std::cell::Cell;
use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, anyhow, bail};
use gpui_kit::assets::IconName as L;
use gpui_kit::component::{Icon, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;
use rf_player::{Player, PlayerState};

use super::rb_bf_init::BF_INIT;
use crate::look::viewer::{Prepared, Probe, Viewer};
use crate::t;

/// The card's window: the cover on the left, the tags and the transport on the right.
const WINDOW: (f32, f32) = (720.0, 376.0);

/// How often the transport asks the player where it is.
const TICK: Duration = Duration::from_millis(50);

/// The passphrases of the two BFCodec keys, MD5'd (the cipher takes the digest, not the text).
const KEYS: [[u8; 16]; 2] = [
    // "Konami ReflecBeat For iOS."
    [0x8F, 0x26, 0xF6, 0x77, 0x51, 0xAD, 0x54, 0x94, 0x15, 0x3A, 0x6C, 0x98, 0xFA, 0x85, 0xFE, 0x1F],
    // "Konami ReflecBeatplus."
    [0x40, 0x4B, 0xD8, 0x02, 0x6B, 0xEC, 0x64, 0x66, 0xE5, 0x32, 0xDB, 0xF0, 0x2D, 0x0D, 0xE5, 0xE4],
];

/// The fixed CBC chain the game starts from.
const IV: [u8; 8] = [0xE3, 0x66, 0x31, 0xDA, 0x2C, 0x85, 0xA0, 0x64];

const PNG_SIGNATURE: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

/// A guard against a malformed package claiming gigabytes for one entry.
const MAX_ENTRY: u64 = 64 << 20;

#[derive(Default)]
pub struct RbViewer {
    view: Option<Entity<RbView>>,
}

impl Viewer for RbViewer {
    fn name(&self) -> &'static str {
        "rb"
    }
    fn priority(&self) -> i32 {
        // ahead of the archive viewer: a .rb is a ZIP too
        -2
    }
    fn can_handle(&self, f: &Probe) -> bool {
        // Ruby scripts are `.rb` too; a chart package starts with a ZIP header
        f.is_file() && f.ext == "rb" && f.head.starts_with(b"PK")
    }
    fn prepare(&mut self, f: &Probe, cx: &mut App) -> Prepared {
        self.cleanup();
        let path = f.path.clone();
        self.view = Some(cx.new(|cx| RbView::new(path, cx)));
        let mut p = Prepared::new(WINDOW, super::file_name(&f.path));
        p.resizable = false;
        p
    }
    fn render(&mut self, _window: &mut Window, _cx: &mut App) -> AnyElement {
        self.view.as_ref().map_or_else(|| div().into_any_element(), |v| v.clone().into_any_element())
    }
    fn cleanup(&mut self) {
        self.view = None;
    }
}

struct RbView {
    path: PathBuf,
    /// None until `info` has been read.
    meta: Option<RbMeta>,
    error: Option<String>,
    cover: Option<Arc<RenderImage>>,
    player: Option<Player>,
    state: PlayerState,
    volume: f32,
    looping: bool,
    /// The fraction under the pointer while the timeline is dragged.
    scrub: Option<f64>,
    /// Playback was paused for the drag and goes on when it ends.
    scrub_resume: bool,
    bar: Rc<Cell<Option<Bounds<Pixels>>>>,
    _load: Option<Task<()>>,
    _tick: Option<Task<()>>,
    /// Dropped after the player: the file is deleted once nothing plays it.
    _audio: Option<TempAudio>,
}

#[derive(Clone)]
struct RbMeta {
    id: Option<String>,
    title: String,
    artist: Option<String>,
    bpm: Option<String>,
    basic: Option<i64>,
    medium: Option<i64>,
    hard: Option<i64>,
}

struct RbLoaded {
    meta: RbMeta,
    cover: Option<(u32, u32, Vec<u8>)>,
    audio: Option<TempAudio>,
}

impl RbView {
    fn new(path: PathBuf, cx: &mut Context<Self>) -> Self {
        let s = cx.global::<crate::look::config::LookSettings>();
        let (volume, looping) = (s.look_volume.clamp(0.0, 1.0), s.look_loop);
        let mut v = Self {
            path,
            meta: None,
            error: None,
            cover: None,
            player: None,
            state: PlayerState::default(),
            volume,
            looping,
            scrub: None,
            scrub_resume: false,
            bar: Default::default(),
            _load: None,
            _tick: None,
            _audio: None,
        };
        v.start_load(cx);
        cx.on_release(|v: &mut Self, cx| {
            v.player = None;
            if let Some(c) = v.cover.take() {
                cx.drop_image(c, None);
            }
        })
        .detach();
        v
    }

    fn start_load(&mut self, cx: &mut Context<Self>) {
        let path = self.path.clone();
        let job = cx.background_spawn(async move { load(&path) });
        self._load = Some(cx.spawn(async move |this, cx| {
            let r = job.await;
            let _ = this.update(cx, |v, cx| v.loaded(r, cx));
        }));
    }

    fn loaded(&mut self, r: anyhow::Result<RbLoaded>, cx: &mut Context<Self>) {
        match r {
            Ok(RbLoaded { meta, cover, audio }) => {
                self.meta = Some(meta);
                if let Some((w, h, pixels)) = cover {
                    self.cover = render_image(w, h, pixels);
                }
                if let Some(audio) = audio {
                    match rf_player::open(&audio.path) {
                        Ok(media) => {
                            let mut p = Player::new(media, sink());
                            p.set_volume(self.volume);
                            p.set_loop(self.looping);
                            p.play();
                            self.state = p.state();
                            self.player = Some(p);
                            self._audio = Some(audio);
                            self.start_tick(cx);
                        }
                        Err(e) => {
                            log::warn!("look rb: {}: {e:#}", audio.path.display());
                            self._audio = Some(audio);
                        }
                    }
                }
            }
            Err(e) => self.error = Some(format!("{e:#}")),
        }
        cx.notify();
    }

    fn start_tick(&mut self, cx: &mut Context<Self>) {
        self._tick = Some(cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(TICK).await;
            let alive = this.update(cx, |v, cx| {
                let Some(p) = v.player.as_ref() else { return false };
                let st = p.state();
                // the bar does not need every 50 ms update; the button and the end do
                let coarse = |s: &PlayerState| ((s.position * 10.0) as i64, s.playing, s.ended, (s.duration * 10.0) as i64);
                if coarse(&st) != coarse(&v.state) {
                    cx.notify();
                }
                v.state = st;
                true
            });
            if !alive.unwrap_or(false) {
                break;
            }
        }));
    }

    fn play_state(&self) -> (bool, f64, f64) {
        if let Some(p) = &self.player {
            let s = p.state();
            (s.playing, s.position, s.duration)
        } else {
            (false, 0.0, 0.0)
        }
    }

    fn toggle_play(&mut self, cx: &mut Context<Self>) {
        if let Some(p) = &mut self.player {
            if p.state().playing {
                p.pause();
            } else {
                p.play();
            }
            self.state = p.state();
            cx.notify();
        }
    }

    fn scrub_to(&mut self, f: f64, cx: &mut Context<Self>) {
        let f = f.clamp(0.0, 1.0);
        if self.scrub.is_none() {
            self.scrub_resume = self.player.as_ref().is_some_and(|p| p.state().playing);
            if let Some(p) = &mut self.player {
                p.pause();
            }
        }
        self.scrub = Some(f);
        cx.notify();
    }

    fn end_scrub(&mut self, cx: &mut Context<Self>) {
        let Some(f) = self.scrub.take() else { return };
        if let Some(p) = &mut self.player {
            let dur = p.state().duration;
            p.seek(f * dur);
            if self.scrub_resume {
                p.play();
            }
            self.state = p.state();
        }
        self.scrub_resume = false;
        cx.notify();
    }

    fn card(&mut self, p: &crate::theme::Palette, meta: &RbMeta, cx: &mut Context<Self>) -> AnyElement {
        let accent = p.accent;
        let cover = self.cover.clone();
        let art = div()
            .size(px(260.))
            .flex_shrink_0()
            .rounded(px(14.))
            .overflow_hidden()
            .flex()
            .items_center()
            .justify_center()
            .map(|d| match cover {
                Some(c) => d.child(gpui_kit::img(c).size_full().object_fit(ObjectFit::Cover)).into_any_element(),
                None => d
                    .bg(accent.opacity(0.16))
                    .border_1()
                    .border_color(accent.opacity(0.28))
                    .child(Icon::new(L::Music).size(px(84.)).text_color(accent))
                    .into_any_element(),
            });
        let artist = meta.artist.clone();
        let title = div()
            .text_2xl()
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(p.text)
            .line_clamp(2)
            .overflow_hidden()
            .child(meta.title.clone());
        let facts = h_flex()
            .gap_8()
            .pt_3()
            .child(fact(p, "BPM", meta.bpm.clone().unwrap_or_else(|| "—".into())))
            .child(fact(p, "ID", meta.id.clone().unwrap_or_else(|| "—".into())));
        let levels = h_flex()
            .gap_2()
            .pt_3()
            .when_some(meta.basic, |d, v| d.child(level_chip(p, "BAS", v, rgb(0x4F_C3_F7).into())))
            .when_some(meta.medium, |d, v| d.child(level_chip(p, "MED", v, rgb(0x66_BB_6A).into())))
            .when_some(meta.hard, |d, v| d.child(level_chip(p, "HAR", v, rgb(0xEF_53_50).into())));
        let transport = self.render_transport(p, accent, cx);
        h_flex()
            .size_full()
            .px_6()
            .pt_5()
            .pb_4()
            .gap_6()
            .items_start()
            .child(art)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .gap_1()
                    .child(title)
                    .when_some(artist, |d, a| d.child(div().text_sm().text_color(p.text_secondary).truncate().child(a)))
                    .child(facts)
                    .child(levels)
                    .child(div().pt_4())
                    .child(transport),
            )
            .into_any_element()
    }

    fn render_transport(&self, p: &crate::theme::Palette, accent: Hsla, cx: &mut Context<Self>) -> AnyElement {
        let (playing, pos, dur) = self.play_state();
        let reported = if dur > 0.0 { (pos / dur).clamp(0.0, 1.0) } else { 0.0 };
        let shown = self.scrub.unwrap_or(reported);
        let shown_at = if self.scrub.is_some() { shown * dur } else { pos };
        let playing = playing || self.scrub_resume;
        let rest = p.text.opacity(0.22);
        let bar = self.bar.clone();
        let timeline = div()
            .id("rb-seek")
            .flex_1()
            .min_w_0()
            .h(px(32.))
            .flex()
            .items_center()
            .cursor_pointer()
            .child({
                let bar = bar.clone();
                canvas(move |b, _, _| bar.set(Some(b)), |_, _, _, _| {}).absolute().size_full()
            })
            .child(div().w_full().h(px(5.)).rounded_full().bg(rest).child(div().h_full().w(relative(shown as f32)).rounded_full().bg(accent)))
            .on_mouse_down(MouseButton::Left, cx.listener(move |v, ev: &MouseDownEvent, _, cx| {
                if let Some(b) = bar.get() {
                    v.scrub_to((f32::from(ev.position.x - b.origin.x) / f32::from(b.size.width).max(1.0)) as f64, cx);
                }
                cx.stop_propagation();
            }))
            .on_drag(SeekDrag, |_, _, _, cx| cx.new(|_| SeekGhost))
            .on_drag_move(cx.listener(|v, ev: &DragMoveEvent<SeekDrag>, _, cx| {
                if v.scrub.is_none() {
                    return;
                }
                if ev.event.pressed_button != Some(MouseButton::Left) {
                    v.end_scrub(cx);
                    return;
                }
                let b = ev.bounds;
                v.scrub_to((f32::from(ev.event.position.x - b.origin.x) / f32::from(b.size.width).max(1.0)) as f64, cx);
            }))
            .on_mouse_up(MouseButton::Left, cx.listener(|v, _: &MouseUpEvent, _, cx| v.end_scrub(cx)))
            .on_mouse_up_out(MouseButton::Left, cx.listener(|v, _: &MouseUpEvent, _, cx| v.end_scrub(cx)));
        let play: AnyElement = if self.player.is_some() {
            div()
                .id("rb-play")
                .size(px(64.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .rounded_full()
                .cursor_pointer()
                .bg(accent)
                .hover(|s| s.opacity(0.9))
                .child(Icon::new(if playing { L::Pause } else { L::Play }).size(px(26.)).text_color(white()))
                .on_click(cx.listener(|v, _, _, cx| v.toggle_play(cx)))
                .into_any_element()
        } else {
            div()
                .size(px(64.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .rounded_full()
                .bg(p.text.opacity(0.08))
                .child(Icon::new(L::Play).size(px(26.)).text_color(p.text_tertiary))
                .into_any_element()
        };
        let elapsed = clock(shown_at);
        let total = clock(dur);
        v_flex()
            .w_full()
            .gap_2()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .gap_2()
                    .child(div().text_xs().text_color(p.text_tertiary).flex_shrink_0().child(elapsed))
                    .child(timeline)
                    .child(div().text_xs().text_color(p.text_tertiary).flex_shrink_0().child(total)),
            )
            .child(h_flex().w_full().justify_center().child(play))
            .into_any_element()
    }
}

impl Render for RbView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = crate::theme::Palette::for_window(window);
        if let Some(e) = &self.error {
            return v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .px_8()
                .child(div().text_sm().text_color(p.danger).child(e.clone()))
                .into_any_element();
        }
        let Some(meta) = self.meta.clone() else {
            return v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_2()
                .child(Icon::new(L::LoaderCircle).size(px(20.)).text_color(p.text_secondary))
                .child(div().text_sm().text_color(p.text_secondary).child(t!("Açılıyor…")))
                .into_any_element();
        };
        self.card(&p, &meta, cx)
    }
}

/// The timeline being dragged (GPUI's drag: its moves arrive wherever the pointer goes).
struct SeekDrag;

/// Nothing follows the pointer while the timeline is dragged.
struct SeekGhost;

impl Render for SeekGhost {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        Empty
    }
}

fn fact(p: &crate::theme::Palette, label: &'static str, value: String) -> AnyElement {
    v_flex()
        .gap_1()
        .child(div().text_xs().text_color(p.text_tertiary).child(label))
        .child(div().text_sm().font_weight(FontWeight::MEDIUM).text_color(p.text).child(value))
        .into_any_element()
}

fn level_chip(p: &crate::theme::Palette, label: &'static str, level: i64, color: Hsla) -> AnyElement {
    h_flex()
        .gap_1()
        .items_center()
        .px_2()
        .py(px(3.))
        .rounded(px(6.))
        .bg(p.text.opacity(0.06))
        .child(div().size(px(6.)).rounded_full().bg(color))
        .child(div().text_xs().font_weight(FontWeight::MEDIUM).text_color(p.text_tertiary).child(label))
        .child(div().text_xs().font_weight(FontWeight::MEDIUM).text_color(p.text).child(level.to_string()))
        .into_any_element()
}

fn clock(t: f64) -> String {
    let t = t.max(0.0) as u64;
    if t >= 3600 { format!("{}:{:02}:{:02}", t / 3600, t / 60 % 60, t % 60) } else { format!("{}:{:02}", t / 60, t % 60) }
}

fn sink() -> Box<dyn rf_player::AudioSink> {
    if std::env::var_os("RUSTYFILES_MUTE").is_some() {
        return Box::new(rf_player::NullSink::new(48000, 2));
    }
    rf_player::wasapi_sink().unwrap_or_else(|e| {
        log::warn!("look rb audio: {e:#}");
        Box::new(rf_player::NullSink::new(48000, 2))
    })
}

fn render_image(width: u32, height: u32, data: Vec<u8>) -> Option<Arc<RenderImage>> {
    let buf = image::RgbaImage::from_raw(width, height, data)?;
    Some(Arc::new(RenderImage::new(vec![image::Frame::new(buf)])))
}

/// A decrypted copy of `bgm` in the temp folder; removed when the preview lets it go.
struct TempAudio {
    path: PathBuf,
}

impl Drop for TempAudio {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn load(path: &Path) -> anyhow::Result<RbLoaded> {
    let file = File::open(path).with_context(|| path.display().to_string())?;
    let mut zip = zip::ZipArchive::new(file).with_context(|| format!("{}: not a ZIP", path.display()))?;
    let raw_info = read_entry(&mut zip, "info")?;
    let (plist, key) = match parse_plist(&raw_info) {
        Some(p) => (p, None),
        None => {
            let mut found = None;
            for key in KEYS {
                let Ok(plain) = bf_decipher(&key, &raw_info) else { continue };
                if let Some(p) = parse_plist(&plain) {
                    found = Some((p, Some(key)));
                    break;
                }
            }
            found.ok_or_else(|| anyhow!("info: neither plain nor a known BFCodec key"))?
        }
    };
    let meta = meta_from(&plist, path);
    let cover = ["artwork2x", "artwork"].iter().find_map(|name| {
        let raw = read_entry(&mut zip, name).ok()?;
        let raw = decipher(key, raw).ok()?;
        decode_image(&raw).ok()
    });
    let audio = read_entry(&mut zip, "bgm").ok().and_then(|raw| {
        let data = decipher(key, raw).ok()?;
        write_temp(&data, meta.id.as_deref()).ok()
    });
    Ok(RbLoaded { meta, cover, audio })
}

fn read_entry(zip: &mut zip::ZipArchive<File>, name: &str) -> anyhow::Result<Vec<u8>> {
    let mut entry = zip.by_name(name).with_context(|| format!("no {name} entry"))?;
    let size = entry.size();
    if size > MAX_ENTRY {
        bail!("{name}: {size} bytes is too large");
    }
    let mut data = Vec::with_capacity(size as usize);
    entry.read_to_end(&mut data)?;
    Ok(data)
}

fn decipher(key: Option<[u8; 16]>, data: Vec<u8>) -> anyhow::Result<Vec<u8>> {
    match key {
        Some(k) => bf_decipher(&k, &data),
        None => Ok(data),
    }
}

fn write_temp(data: &[u8], id: Option<&str>) -> anyhow::Result<TempAudio> {
    let dir = std::env::temp_dir().join("rustyfiles-rb");
    std::fs::create_dir_all(&dir)?;
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let id: String = id
        .unwrap_or("rb")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .take(32)
        .collect();
    let id = if id.is_empty() { "rb" } else { id.as_str() };
    let name = format!("{id}-{}-{seq}.{}", std::process::id(), audio_ext(data));
    let path = dir.join(name);
    std::fs::write(&path, data)?;
    Ok(TempAudio { path })
}

fn audio_ext(data: &[u8]) -> &'static str {
    if data.starts_with(b"OggS") {
        "ogg"
    } else if data.starts_with(b"RIFF") {
        "wav"
    } else if data.starts_with(b"ID3") || data.first() == Some(&0xFF) {
        "mp3"
    } else {
        "m4a"
    }
}

fn meta_from(plist: &HashMap<String, String>, path: &Path) -> RbMeta {
    let text = |key: &str| plist.get(key).map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let int = |key: &str| plist.get(key).and_then(|s| s.trim().parse::<i64>().ok());
    let title = text("MusicName").or_else(|| text("MusicNameRoman")).unwrap_or_else(|| {
        path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "REFLEC BEAT".into())
    });
    let bpm = match (int("BpmMin"), int("BpmMax")) {
        (Some(a), Some(b)) if b != a => Some(format!("{a} – {b}")),
        (Some(a), _) => Some(a.to_string()),
        (_, Some(b)) => Some(b.to_string()),
        _ => None,
    };
    RbMeta {
        id: text("ID").or_else(|| plist.get("ID").map(|s| s.trim().to_string())),
        title,
        artist: text("ArtistName"),
        bpm,
        basic: int("Basic"),
        medium: int("Medium"),
        hard: int("Hard"),
    }
}

/// The first dictionary of an Apple XML plist, as key → text. Values this reader does not need
/// (data, dates, nested containers) are kept as their raw text.
fn parse_plist(xml: &[u8]) -> Option<HashMap<String, String>> {
    let text = std::str::from_utf8(xml).ok()?;
    if !text.contains("<plist") || !text.contains("<dict") {
        return None;
    }
    let start = text.find("<dict")?;
    let mut rest = &text[start..];
    let mut out = HashMap::new();
    loop {
        let Some(key_at) = rest.find("<key>") else { break };
        if rest.find("</dict>").is_some_and(|end| end < key_at) {
            break;
        }
        rest = &rest[key_at + 5..];
        let Some(key_end) = rest.find("</key>") else { break };
        let key = unescape_xml(&rest[..key_end]);
        rest = &rest[key_end + 6..];
        let Some(lt) = rest.find('<') else { break };
        rest = &rest[lt + 1..];
        let Some(gt) = rest.find('>') else { break };
        let tag_raw = &rest[..gt];
        let self_closing = tag_raw.ends_with('/');
        let tag = tag_raw.trim_end_matches('/').trim();
        rest = &rest[gt + 1..];
        if self_closing {
            out.insert(key, (tag == "true").to_string());
            continue;
        }
        let close = format!("</{tag}>");
        let Some(end) = rest.find(&close) else { break };
        let raw = &rest[..end];
        let value = if tag == "data" { raw.split_whitespace().collect::<String>() } else { unescape_xml(raw.trim()) };
        out.insert(key, value);
        rest = &rest[end + close.len()..];
    }
    if out.contains_key("MusicName") || out.contains_key("ID") { Some(out) } else { None }
}

fn unescape_xml(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        out.push_str(&rest[..i]);
        let tail = &rest[i..];
        let Some(j) = tail.find(';') else {
            out.push_str(tail);
            return out;
        };
        let entity = &tail[1..j];
        let ch = match entity {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" => Some('\''),
            _ if entity.starts_with("#x") || entity.starts_with("#X") => {
                u32::from_str_radix(&entity[2..], 16).ok().and_then(char::from_u32)
            }
            _ if entity.starts_with('#') => entity[1..].parse::<u32>().ok().and_then(char::from_u32),
            _ => None,
        };
        match ch {
            Some(c) => out.push(c),
            None => {
                out.push('&');
                out.push_str(entity);
                out.push(';');
            }
        }
        rest = &tail[j + 1..];
    }
    out.push_str(rest);
    out
}

/// A package image: a standard PNG, or Apple's CgBI variant turned into RGBA.
fn decode_image(data: &[u8]) -> anyhow::Result<(u32, u32, Vec<u8>)> {
    if data.starts_with(PNG_SIGNATURE) && data.get(12..16).is_some_and(|s| s == b"CgBI") {
        return cgbi_rgba(data);
    }
    let img = image::load_from_memory(data)?;
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    Ok((w, h, rgba.into_raw()))
}

/// Apple's CgBI PNG: the IDAT stream is raw deflate with no zlib wrapper, and the pixels are
/// premultiplied BGRA. Unfiltered and turned back into RGBA here.
fn cgbi_rgba(data: &[u8]) -> anyhow::Result<(u32, u32, Vec<u8>)> {
    if !data.starts_with(PNG_SIGNATURE) {
        bail!("CgBI: not a PNG");
    }
    let mut ihdr = None;
    let mut idat = Vec::new();
    let mut off = 8;
    while off + 8 <= data.len() {
        let n = u32::from_be_bytes(data[off..off + 4].try_into().unwrap()) as usize;
        let kind = &data[off + 4..off + 8];
        let start = off + 8;
        let end = start + n;
        if end > data.len() {
            bail!("CgBI: truncated chunk");
        }
        if kind == b"IHDR" {
            ihdr = Some(&data[start..end]);
        } else if kind == b"IDAT" {
            idat.extend_from_slice(&data[start..end]);
        } else if kind == b"IEND" {
            break;
        }
        off = end + 4;
    }
    let ihdr = ihdr.ok_or_else(|| anyhow!("CgBI: no IHDR"))?;
    if ihdr.len() != 13 {
        bail!("CgBI: bad IHDR");
    }
    let w = u32::from_be_bytes(ihdr[0..4].try_into().unwrap());
    let h = u32::from_be_bytes(ihdr[4..8].try_into().unwrap());
    if ihdr[8] != 8 || ihdr[9] != 6 || ihdr[12] != 0 {
        bail!("CgBI: unsupported depth {} colour {} interlace {}", ihdr[8], ihdr[9], ihdr[12]);
    }
    if w == 0 || h == 0 || w > 4096 || h > 4096 {
        bail!("CgBI: size {w}x{h}");
    }
    let mut raw = Vec::new();
    flate2::read::DeflateDecoder::new(&idat[..]).read_to_end(&mut raw)?;
    let stride = 1 + (w as usize) * 4;
    if raw.len() < stride * h as usize {
        bail!("CgBI: pixel data short");
    }
    // unfilter in place, standard PNG filters with a four byte pixel
    let bpp = 4usize;
    for y in 0..h as usize {
        let row = y * stride;
        let filter = raw[row];
        for i in 0..(w as usize) * 4 {
            let x = row + 1 + i;
            let left = if i >= bpp { raw[x - bpp] } else { 0 };
            let up = if y > 0 { raw[x - stride] } else { 0 };
            let up_left = if y > 0 && i >= bpp { raw[x - stride - bpp] } else { 0 };
            let add = match filter {
                0 => 0,
                1 => left,
                2 => up,
                3 => ((u16::from(left) + u16::from(up)) / 2) as u8,
                4 => paeth(left, up, up_left),
                other => bail!("CgBI: filter {other}"),
            };
            raw[x] = raw[x].wrapping_add(add);
        }
    }
    let mut rgba = vec![0u8; (w as usize) * (h as usize) * 4];
    for y in 0..h as usize {
        let src = y * stride + 1;
        let dst = y * (w as usize) * 4;
        for x in 0..w as usize {
            let b = raw[src + x * 4];
            let g = raw[src + x * 4 + 1];
            let r = raw[src + x * 4 + 2];
            let a = raw[src + x * 4 + 3];
            let (r, g, b) = if a > 0 && a < 255 {
                let un = |v: u8| ((u16::from(v) * 255) / u16::from(a)).min(255) as u8;
                (un(r), un(g), un(b))
            } else {
                (r, g, b)
            };
            rgba[dst + x * 4] = r;
            rgba[dst + x * 4 + 1] = g;
            rgba[dst + x * 4 + 2] = b;
            rgba[dst + x * 4 + 3] = a;
        }
    }
    Ok((w, h, rgba))
}

fn paeth(a: u8, b: u8, c: u8) -> u8 {
    let p = i32::from(a) + i32::from(b) - i32::from(c);
    let (pa, pb, pc) = ((p - i32::from(a)).abs(), (p - i32::from(b)).abs(), (p - i32::from(c)).abs());
    if pa <= pb && pa <= pc { a } else if pb <= pc { b } else { c }
}

/// BFCodec: Blowfish with one deviation — F is `(S0[a] + S1[b]) ^ (S2[c] + S3[d])`, not
/// `((S0[a] + S1[b]) ^ S2[c]) + S3[d]`. CBC with a fixed IV and a two-length trailer in the clear.
fn bf_decipher(key: &[u8], data: &[u8]) -> anyhow::Result<Vec<u8>> {
    if data.len() < 8 {
        bail!("BFCodec: {}-byte input is too short", data.len());
    }
    let body = data.len() - 8;
    let original = u32::from_be_bytes(data[body..body + 4].try_into().unwrap()) as usize;
    let padded = u32::from_be_bytes(data[data.len() - 4..].try_into().unwrap()) as usize;
    if padded != body || body != (original + 7) & !7 {
        bail!("BFCodec: bad length trailer");
    }
    let (p, s) = bf_key_schedule(key);
    let mut out = vec![0u8; body];
    let mut chain_l = u32::from_be_bytes(IV[0..4].try_into().unwrap());
    let mut chain_r = u32::from_be_bytes(IV[4..8].try_into().unwrap());
    for off in (0..body).step_by(8) {
        let cl = u32::from_be_bytes(data[off..off + 4].try_into().unwrap());
        let cr = u32::from_be_bytes(data[off + 4..off + 8].try_into().unwrap());
        let (l, r) = bf_decrypt_block(&p, &s, cl, cr);
        out[off..off + 4].copy_from_slice(&(l ^ chain_l).to_be_bytes());
        out[off + 4..off + 8].copy_from_slice(&(r ^ chain_r).to_be_bytes());
        chain_l = cl;
        chain_r = cr;
    }
    out.truncate(original);
    Ok(out)
}

type BfP = [u32; 18];
type BfS = [[u32; 256]; 4];

fn bf_key_schedule(key: &[u8]) -> (BfP, BfS) {
    let mut p = [0u32; 18];
    p.copy_from_slice(&BF_INIT[..18]);
    let mut s = [[0u32; 256]; 4];
    for (box_i, box_s) in s.iter_mut().enumerate() {
        box_s.copy_from_slice(&BF_INIT[18 + box_i * 256..18 + (box_i + 1) * 256]);
    }
    let mut pos = 0;
    for word in &mut p {
        let mut w = 0u32;
        for _ in 0..4 {
            w = (w << 8) | u32::from(key[pos % key.len()]);
            pos += 1;
        }
        *word ^= w;
    }
    let (mut l, mut r) = (0u32, 0u32);
    for i in (0..18).step_by(2) {
        (l, r) = bf_encrypt_block(&p, &s, l, r);
        p[i] = l;
        p[i + 1] = r;
    }
    for box_i in 0..4 {
        for i in (0..256).step_by(2) {
            (l, r) = bf_encrypt_block(&p, &s, l, r);
            s[box_i][i] = l;
            s[box_i][i + 1] = r;
        }
    }
    (p, s)
}

fn bf_f(s: &BfS, x: u32) -> u32 {
    let a = (x >> 24) as u8 as usize;
    let b = (x >> 16) as u8 as usize;
    let c = (x >> 8) as u8 as usize;
    let d = x as u8 as usize;
    (s[0][a].wrapping_add(s[1][b])) ^ (s[2][c].wrapping_add(s[3][d]))
}

fn bf_encrypt_block(p: &BfP, s: &BfS, mut l: u32, mut r: u32) -> (u32, u32) {
    for i in (0..16).step_by(2) {
        l ^= p[i];
        r ^= bf_f(s, l);
        r ^= p[i + 1];
        l ^= bf_f(s, r);
    }
    l ^= p[16];
    r ^= p[17];
    (r, l)
}

fn bf_decrypt_block(p: &BfP, s: &BfS, mut l: u32, mut r: u32) -> (u32, u32) {
    for i in (2..=16).rev().step_by(2) {
        l ^= p[i + 1];
        r ^= bf_f(s, l);
        r ^= p[i];
        l ^= bf_f(s, r);
    }
    l ^= p[1];
    r ^= p[0];
    (r, l)
}

#[cfg(test)]
mod tests {
    // (not `use super::*`: the toolkit's glob brings its own `test` attribute, which would shadow the built-in one)
    use super::{KEYS, PNG_SIGNATURE, bf_decipher, cgbi_rgba, parse_plist};

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap()).collect()
    }

    /// The two vectors were made with the Go reader (`bfEncipher`) of the same passphrases.
    #[test]
    fn bfcodec_deciphers_the_two_known_keys() {
        let plain = b"Reflec Beat chart info: test 1234567890";
        let vectors = [
            "d4d0d33786df6b3f78919343d0c9684d864f82599a0e8ed51c67ec072633b50c1fa2b156cd9929110000002700000028",
            "5d1863ef33d3b09afbff285baa291f0c7a9493329428a90696edb6e012f4442b723bcffd9e42c9480000002700000028",
        ];
        for (i, v) in vectors.iter().enumerate() {
            assert_eq!(bf_decipher(&KEYS[i], &hex(v)).unwrap(), plain, "key {i}");
        }
    }

    #[test]
    fn plist_reads_keys_values_and_entities() {
        let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict>
<key>ID</key><integer>100000688</integer>
<key>MusicName</key><string>Nostalgia &amp; Lost</string>
<key>ArtistName</key><string>U1 overground</string>
<key>BpmMin</key><integer>172</integer>
<key>Flag</key><true/>
</dict></plist>"#;
        let p = parse_plist(xml).unwrap();
        assert_eq!(p.get("ID").unwrap(), "100000688");
        assert_eq!(p.get("MusicName").unwrap(), "Nostalgia & Lost");
        assert_eq!(p.get("ArtistName").unwrap(), "U1 overground");
        assert_eq!(p.get("Flag").unwrap(), "true");
        assert!(parse_plist(b"<html><body>not a plist</body></html>").is_none());
    }

    #[test]
    fn cgbi_png_turns_into_rgba() {
        use std::io::Write as _;
        fn chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
            let mut out = (data.len() as u32).to_be_bytes().to_vec();
            out.extend_from_slice(kind);
            out.extend_from_slice(data);
            out.extend_from_slice(&[0, 0, 0, 0]);
            out
        }
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&1u32.to_be_bytes());
        ihdr.extend_from_slice(&1u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        let mut deflate = Vec::new();
        {
            let mut enc = flate2::write::DeflateEncoder::new(&mut deflate, flate2::Compression::default());
            enc.write_all(&[0, 0x40, 0x80, 0xC0, 0xFF]).unwrap();
            enc.finish().unwrap();
        }
        let mut png = PNG_SIGNATURE.to_vec();
        png.extend(chunk(b"CgBI", &[]));
        png.extend(chunk(b"IHDR", &ihdr));
        png.extend(chunk(b"IDAT", &deflate));
        png.extend(chunk(b"IEND", &[]));
        let (w, h, rgba) = cgbi_rgba(&png).unwrap();
        assert_eq!((w, h), (1, 1));
        assert_eq!(rgba, vec![0xC0, 0x80, 0x40, 0xFF]);
    }
}
