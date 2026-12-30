//! Plays a test video with a video plugin, the way the client shows a screen:
//! in the plugin's view, or as pictures from memory. For trying out a plugin,
//! and for measuring how smooth it is; the button switches between the two.
//!
//! `cargo run --release -p sleep-desktop --example player -- <video plugin folder> [option]...`
//!
//! * `memory`: start with pictures from memory
//! * `window` or `slot`: keep changing the size of the window, or of the video in it
//! * `lag`: paint magenta where the view has not caught up with its element
//! * `drift`: 60.2 pictures a second, so that they arrive at every point between
//!   two refreshes of the screen in turn
//! * `switch`: switch between the two ways twice a second
//! * `menu`: start with the menu open
//! * `4k`: 3840x2160 instead of 1920x1080
//! * a number: quit after so many seconds

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow};
use gpui::{
    AppContext, Bounds, Context, InteractiveElement, IntoElement, NativeView, ParentElement, Render, RenderImage,
    StatefulInteractiveElement, Styled, StyledImage, Window, WindowBounds, WindowOptions, div, prelude::FluentBuilder,
    px, rgb, rgba, size,
};
use openh264_plugin::{Encoder, Frame};
use sleep_plugin_host::viewer::{Picture, Shown, Viewer, Watcher};
use sleep_plugin_kit::encoding::{Encoder as _, EncoderConfig, suggested_bitrate};
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

/// The examples have to encode pictures of their own, not a screen.
#[path = "../../../plugins/video-portable/src/codec.rs"]
#[allow(dead_code)]
mod openh264_plugin;

const FPS: u32 = 60;
/// Encoded in advance and repeated, so that only decoding is measured.
const LOOP: u32 = 240;

/// Everything is measured in 120ths of the width: a green frame, a running
/// bar to judge the motion by, and the number of the picture in eight
/// black or white squares, for a program that watches the screen.
fn picture(width: u32, height: u32, n: u32) -> Frame {
    let unit = width / 120;
    let mut data = vec![0u8; (width * height * 4) as usize];
    let mut fill = |x: u32, y: u32, w: u32, h: u32, [r, g, b]: [u8; 3]| {
        for row in y..(y + h).min(height) {
            for column in x..(x + w).min(width) {
                let i = ((row * width + column) * 4) as usize;
                data[i..i + 4].copy_from_slice(&[b, g, r, 255]);
            }
        }
    };
    fill(0, 0, width, height, [0, 220, 0]);
    fill(unit, unit, width - 2 * unit, height - 2 * unit, [40, 44, 60]);
    let bar = unit + (width - 6 * unit) * (n % 120) / 120;
    fill(bar, 14 * unit, 4 * unit, 20 * unit, [240, 240, 240]);
    for bit in 0..8 {
        let v = if n >> bit & 1 == 1 { 255 } else { 0 };
        fill((36 + 6 * bit) * unit, 50 * unit, 6 * unit, 6 * unit, [v; 3]);
    }
    Frame { width, height, stride: width * 4, data: Arc::new(data) }
}

fn record(width: u32, height: u32) -> Vec<Vec<u8>> {
    let config = EncoderConfig { width, height, fps: FPS, bitrate: suggested_bitrate(width, height, FPS) };
    let (tx, packets) = mpsc::channel();
    let on_packet = move |_, _, data: &[u8]| drop(tx.send(data.to_vec()));
    let mut encoder = Encoder::new(config, Box::new(on_packet)).expect("an encoder");
    for n in 0..LOOP {
        encoder.encode(&picture(width, height, n), u64::from(n) * 1500, n == 0).expect("an encoded picture");
    }
    // Fewer than pictures if the encoder has skipped some.
    packets.try_iter().collect()
}

#[derive(Default)]
struct Counters {
    decoded: AtomicU32,
    rendered: AtomicU32,
}

/// Plays until `stop` is set.
fn play(packets: &[Vec<u8>], interval: Duration, mut viewer: Viewer, counters: &Counters, stop: &AtomicBool) {
    let start = Instant::now();
    for (n, packet) in packets.iter().cycle().enumerate() {
        let due = start + interval * n as u32;
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
        if stop.load(Ordering::Relaxed) {
            return;
        }
        match viewer.decode(packet, (interval * n as u32).as_micros() as u64 * 9 / 100) {
            Ok(()) => drop(counters.decoded.fetch_add(1, Ordering::Relaxed)),
            Err(e) => eprintln!("cannot decode: {e}"),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Resize {
    No,
    Window,
    Slot,
}

struct Player {
    watcher: Watcher,
    packets: Arc<Vec<Vec<u8>>>,
    interval: Duration,
    stop: Arc<AtomicBool>,
    /// The newest picture from memory; the UI is woken when there is one.
    waiting: Arc<Mutex<Option<Picture>>>,
    wake: UnboundedSender<()>,
    native: Option<NativeView>,
    image: Option<Arc<RenderImage>>,
    counters: Arc<Counters>,
    report: String,
    show_lag: bool,
    menu: bool,
    clicks: u32,
    sidebar: f32,
}

impl Player {
    fn open(&self, native: bool) -> Result<Viewer> {
        let (waiting, wake) = (self.waiting.clone(), self.wake.clone());
        let viewer = self.watcher.open(native, move |shown| match shown {
            Shown::Picture(picture) => {
                if waiting.lock().unwrap().replace(picture).is_none() {
                    let _ = wake.send(());
                }
            }
            Shown::Drawn { width, height } => println!("the plugin draws {width}x{height}"),
        });
        viewer.map_err(|e| anyhow!(e))
    }

    fn open_native(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Result<Viewer> {
        let viewer = self.open(true)?;
        let view = viewer.view().context("the plugin has no view")?;
        // SAFETY: on the main thread, and the plugin promises a new view of the
        // system's kind.
        let native = unsafe { NativeView::new(view, window, cx) }?;
        native.set_background(if self.show_lag { rgb(0xff00ff) } else { rgb(0x000000) }, cx);
        self.native = Some(native);
        Ok(viewer)
    }

    fn start(&mut self, native: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.stop.store(true, Ordering::Relaxed);
        self.stop = Arc::default();
        self.native = None;
        let viewer = if native { self.open_native(window, cx) } else { Err(anyhow!("asked not to")) };
        let viewer = viewer.or_else(|e| {
            println!("pictures from memory: {e:#}");
            self.open(false)
        });
        match viewer {
            Ok(viewer) => {
                let (packets, interval) = (self.packets.clone(), self.interval);
                let (counters, stop) = (self.counters.clone(), self.stop.clone());
                std::thread::spawn(move || play(&packets, interval, viewer, &counters, &stop));
            }
            Err(e) => eprintln!("no viewer: {e}"),
        }
        cx.notify();
    }

    fn show(&mut self, cx: &mut Context<Self>) {
        let Some(picture) = self.waiting.lock().unwrap().take() else { return };
        let pixels = image::RgbaImage::from_raw(picture.width, picture.height, picture.data);
        let image = pixels.map(|p| Arc::new(RenderImage::new(vec![image::Frame::new(p)])));
        if let Some(old) = std::mem::replace(&mut self.image, image) {
            cx.drop_image(old, None);
        }
        cx.notify();
    }
}

fn button(id: &'static str, text: impl Into<gpui::SharedString>) -> gpui::Stateful<gpui::Div> {
    div().id(id).px_3().py_1().rounded_md().bg(rgb(0x3e7bfa)).cursor_pointer().child(text.into())
}

impl Render for Player {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.counters.rendered.fetch_add(1, Ordering::Relaxed);
        let video = match (&self.native, &self.image) {
            (Some(view), _) => Some(view.clone().into_any_element()),
            (None, Some(image)) => {
                Some(gpui::img(image.clone()).object_fit(gpui::ObjectFit::Contain).size_full().into_any_element())
            }
            _ => None,
        };
        let native = self.native.is_some();
        let menu = div()
            .absolute()
            .top(px(70.0))
            .left(px(24.0))
            .w(px(260.0))
            .p_4()
            .flex()
            .flex_col()
            .gap_3()
            .rounded_lg()
            .shadow_xl()
            .bg(rgba(0x1f2933dd))
            .occlude()
            .child("Меню GPUI поверх видео")
            .child(button("click", format!("Нажато: {}", self.clicks)).on_click(cx.listener(|this, _, _, cx| {
                this.clicks += 1;
                cx.notify();
            })));
        div()
            .size_full()
            .flex()
            .bg(rgb(0x11131b))
            .text_color(gpui::white())
            .text_sm()
            .child(
                div()
                    .w(px(self.sidebar))
                    .flex_none()
                    .overflow_hidden()
                    .p_4()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(if native {
                        "Рисует плагин (NativeView)"
                    } else {
                        "Рисует GPUI (память)"
                    })
                    .child(button("switch", "Переключить").on_click(cx.listener(move |this, _, window, cx| {
                        this.start(!native, window, cx);
                    })))
                    .child(button("menu", "Меню").on_click(cx.listener(|this, _, _, cx| {
                        this.menu = !this.menu;
                        cx.notify();
                    })))
                    .child(self.report.clone()),
            )
            .child(
                // The cyan line belongs to GPUI: the video has to keep up with it.
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .relative()
                    .border_2()
                    .border_color(rgb(0x00ffff))
                    .bg(gpui::black())
                    .children(video)
                    .child(
                        div()
                            .absolute()
                            .top(px(24.0))
                            .left(px(24.0))
                            .px_3()
                            .py_1()
                            .rounded_full()
                            .bg(rgba(0x000000aa))
                            .child("Подпись поверх видео"),
                    )
                    .when(self.menu, |d| d.child(menu)),
            )
    }
}

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let folder = Path::new(args.first().context("usage: player <video plugin folder> [option]...")?);
    let plugin = sleep_plugin_host::loader::load(folder).map_err(|e| anyhow!(e))?;
    let watcher = Watcher::of(plugin).context("the plugin cannot show what others share")?;
    let has = |name: &str| args.iter().any(|a| a == name);
    let seconds: Option<u64> = args.iter().skip(1).find_map(|a| a.parse().ok());
    let resize = match () {
        () if has("window") => Resize::Window,
        () if has("slot") => Resize::Slot,
        () => Resize::No,
    };
    let (start_native, show_lag, menu, switch) = (!has("memory"), has("lag"), has("menu"), has("switch"));
    let interval = Duration::from_secs_f64(1.0 / if has("drift") { 60.2 } else { f64::from(FPS) });
    let (width, height) = if has("4k") { (3840, 2160) } else { (1920, 1080) };
    println!("encoding {LOOP} pictures of {width}x{height}");
    let packets = Arc::new(record(width, height));

    gpui_platform::application().run(move |cx| {
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(None, size(px(1180.0), px(700.0)), cx))),
            titlebar: Some(gpui::TitlebarOptions { title: Some("Sleep Player".into()), ..Default::default() }),
            ..Default::default()
        };
        cx.on_window_closed(|cx, _| cx.quit()).detach();
        let opened = cx.open_window(options, move |window, cx| {
            cx.new(|cx| {
                let (wake, mut woken) = unbounded_channel();
                let counters = Arc::new(Counters::default());
                let mut this = Player {
                    watcher,
                    packets,
                    interval,
                    stop: Arc::default(),
                    waiting: Arc::default(),
                    wake,
                    native: None,
                    image: None,
                    counters: counters.clone(),
                    report: String::new(),
                    show_lag,
                    menu,
                    clicks: 0,
                    sidebar: 240.0,
                };
                this.start(start_native, window, cx);

                cx.spawn(async move |this, cx| {
                    while woken.recv().await.is_some() {
                        let updated = this.update(cx, |this: &mut Player, cx| this.show(cx));
                        if updated.is_err() {
                            break;
                        }
                    }
                })
                .detach();

                cx.spawn(async move |this, cx| {
                    for second in 1.. {
                        let start = Instant::now();
                        cx.background_executor().timer(Duration::from_secs(1)).await;
                        let time = start.elapsed().as_secs_f64();
                        let rate = |c: &AtomicU32| f64::from(c.swap(0, Ordering::Relaxed)) / time;
                        let report = format!(
                            "декодировано {:.0} к/с, отрисовок UI {:.0} в с",
                            rate(&counters.decoded),
                            rate(&counters.rendered)
                        );
                        println!("{report}");
                        let updated = this.update(cx, |this: &mut Player, cx| {
                            this.report = report;
                            cx.notify();
                        });
                        if updated.is_err() || seconds.is_some_and(|s| second >= s) {
                            cx.update(|cx| cx.quit());
                            break;
                        }
                    }
                })
                .detach();

                if switch {
                    cx.spawn_in(window, async move |this, cx| {
                        loop {
                            cx.background_executor().timer(Duration::from_millis(500)).await;
                            let updated = this.update_in(cx, |this: &mut Player, window, cx| {
                                this.start(this.native.is_none(), window, cx);
                            });
                            if updated.is_err() {
                                break;
                            }
                        }
                    })
                    .detach();
                }

                if resize != Resize::No {
                    cx.spawn_in(window, async move |this, cx| {
                        let start = Instant::now();
                        loop {
                            cx.background_executor().timer(Duration::from_millis(16)).await;
                            let wave = (start.elapsed().as_secs_f32() * 2.5).sin();
                            let updated = this.update_in(cx, |this: &mut Player, window, cx| {
                                if resize == Resize::Window {
                                    window.resize(size(px(1100.0 + 200.0 * wave), px(680.0 + 100.0 * wave)));
                                } else {
                                    this.sidebar = 340.0 + 200.0 * wave;
                                    cx.notify();
                                }
                            });
                            if updated.is_err() {
                                break;
                            }
                        }
                    })
                    .detach();
                }
                this
            })
        });
        cx.spawn(async move |cx| {
            if let Err(e) = opened.await {
                eprintln!("cannot open a window: {e:#}");
                cx.update(|cx| cx.quit());
            }
        })
        .detach();
        cx.activate(true);
    });
    Ok(())
}
